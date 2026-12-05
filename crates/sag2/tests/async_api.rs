//! The async wrappers must agree with the synchronous API, must apply
//! backpressure at the index's query-worker count and must hold a call's
//! permit until its blocking task ends, whether the caller dropped the future
//! or the task failed.

#![cfg(all(feature = "async", feature = "tiktoken"))]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use futures_core::future::Future;
use sag2::{
    AsyncError, AsyncIndex, BatchedJudge, Canceller, Candidate, ChunkProfile, CorpusIndex,
    Document, IndexOptions, Judge, JudgeError, OracleJudge, Profile, RebuildPolicy, RoundUsage,
    SearchContext, SearchOptions, SearchResult,
};

fn corpus() -> [Document<'static>; 5] {
    [
        Document {
            title: "Anchor",
            text: "Anchor birthplace depicts the town.",
            path: None,
            idx: sag2::DocumentIdx::Absent,
        },
        Document {
            title: "Multiple",
            text: "Multiple relates to Anchor directly.",
            path: None,
            idx: sag2::DocumentIdx::Absent,
        },
        Document {
            title: "Bridge",
            text: "Bridge connects Multiple to the town.",
            path: None,
            idx: sag2::DocumentIdx::Absent,
        },
        Document {
            title: "High",
            text: "High value passage about the town.",
            path: None,
            idx: sag2::DocumentIdx::Absent,
        },
        Document {
            title: "Series",
            text: "Series orders the remaining passages.",
            path: None,
            idx: sag2::DocumentIdx::Absent,
        },
    ]
}

fn open_index(directory: &Path) -> CorpusIndex {
    let documents = corpus();
    let (index, _) = CorpusIndex::open(
        &directory.join("async.sqlite"),
        &documents,
        "fixture",
        IndexOptions {
            chunk_chars: 2200,
            index_workers: 1,
            source_dir: None,
            profile: Profile::Sag2ZhV1,
            chunk_profile: ChunkProfile::default(),
            dictionary_dir: None,
            incremental: false,
            rebuild: RebuildPolicy::Always,
            force: false,
        },
    )
    .expect("build the fixture index");
    index
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("build a current-thread runtime")
}

/// Bound for the waits that poll a state the product gives no signal for;
/// generous, because a loaded runner only slows the blocking pool.
const WAIT: Duration = Duration::from_secs(60);

/// Yields until `condition` holds; fails the test after `limit`.
async fn wait_for(limit: Duration, what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + limit;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::task::yield_now().await;
    }
}

/// The futures are moved into tokio tasks in real use; assert the bound at
/// compile time.
fn assert_send<F: Future + Send>(future: F) -> F {
    future
}

#[test]
fn async_search_matches_the_synchronous_loop() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let expression = index
        .match_query("anchor birthplace depicts")
        .expect("query");
    let excluded = BTreeSet::new();
    let sync_hits = index
        .retrieve(&expression, &excluded, 5, None)
        .expect("sync retrieve");
    let sync_result = sag2::search(
        &index,
        &BatchedJudge::new(OracleJudge::new()),
        "anchor birthplace depicts",
        &SearchOptions::default(),
    )
    .expect("sync search");

    let async_index = AsyncIndex::new(open_index(directory.path()));
    assert_eq!(
        async_index.available_permits(),
        async_index.index().query_workers()
    );

    runtime().block_on(async {
        let hits = assert_send(async_index.retrieve(&expression, excluded, 5, None))
            .await
            .expect("async retrieve");
        assert_eq!(hits, sync_hits);

        let judge: Arc<dyn Judge> = Arc::new(BatchedJudge::new(OracleJudge::new()));
        let result = assert_send(async_index.search(
            judge,
            "anchor birthplace depicts",
            SearchOptions::default(),
        ))
        .await
        .expect("async search");
        assert_eq!(result.candidates, sync_result.candidates);
        assert_eq!(result.baseline, sync_result.baseline);
        assert_eq!(result.trace, sync_result.trace);
        assert_eq!(result.usage, sync_result.usage);
        assert_eq!(result.algorithm, sync_result.algorithm);
    });
}

#[test]
fn async_open_reads_an_existing_index() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("async.sqlite");
    let _ = open_index(directory.path());

    runtime().block_on(async {
        let index = AsyncIndex::open(&path, Profile::Sag2ZhV1)
            .await
            .expect("async open");
        let expression = index.index().match_query("anchor").expect("query");
        let hits = assert_send(index.retrieve(&expression, BTreeSet::new(), 3, None))
            .await
            .expect("async retrieve");
        assert!(!hits.is_empty(), "the fixture index should match anchor");
    });
}

#[test]
fn async_expansion_matches_the_synchronous_call() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let seeds = vec![sag2::Seed {
        document_id: 1,
        jev_score: 1.0,
        content: "Anchor birthplace depicts the town.".to_owned(),
    }];
    let sync_terms = index
        .expansion_terms("anchor birthplace", &seeds, 20)
        .expect("sync expansion");

    let async_index = AsyncIndex::new(open_index(directory.path()));
    let terms = runtime()
        .block_on(assert_send(async_index.expansion(
            "anchor birthplace",
            seeds.clone(),
            20,
        )))
        .expect("async expansion");
    assert_eq!(terms, sync_terms);
}

/// Reports entering `score`, then blocks until the test releases it and fails
/// the round.
struct BlockingJudge {
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl Judge for BlockingJudge {
    fn score(
        &self,
        _query: &str,
        _candidates: &[Candidate],
        _evidence: &[Candidate],
        _context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        let _ = self.entered.send(());
        let _ = self.release.lock().expect("release receiver").recv();
        Err(JudgeError::Contract {
            detail: "released by the test".to_owned(),
        })
    }
}

/// Releases a [`BlockingJudge`] when dropped, so that a failed assertion does
/// not leave its blocking task running: the runtime waits for it to end.
/// [`Stoppable`]'s judge and its gate are let go the same way.
struct ReleaseOnDrop<T: Default>(mpsc::Sender<T>);

impl<T: Default> Drop for ReleaseOnDrop<T> {
    fn drop(&mut self) {
        let _ = self.0.send(T::default());
    }
}

/// A judge that panics inside `score`.
struct PanickingJudge;

impl Judge for PanickingJudge {
    fn score(
        &self,
        _query: &str,
        _candidates: &[Candidate],
        _evidence: &[Candidate],
        _context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        panic!("the judge under test panicked")
    }
}

/// A judge without a [`Judge::canceller`] — [`BlockingJudge`] here — cannot
/// be stopped, so an aborted search keeps its permit until the judge
/// returns.  A judge that returns a handle is stopped by the drop instead
/// (`an_aborted_search_returns_the_permit_when_the_judge_stops`).
#[test]
fn an_aborted_search_holds_its_permit_until_the_judge_returns() {
    let directory = tempfile::tempdir().expect("temp dir");
    let async_index = Arc::new(AsyncIndex::new(open_index(directory.path())));
    let workers = async_index.index().query_workers();
    let (entered, entries) = mpsc::channel();
    let (release, releases) = mpsc::channel();
    let judge: Arc<dyn Judge> = Arc::new(BlockingJudge {
        entered,
        release: Mutex::new(releases),
    });

    runtime().block_on(async {
        // Dropped however the block ends, before the runtime is.
        let _release_on_unwind = ReleaseOnDrop(release.clone());
        let index = Arc::clone(&async_index);
        let search = tokio::spawn(async move {
            index
                .search(judge, "anchor birthplace depicts", SearchOptions::default())
                .await
        });

        wait_for(WAIT, "the judge to enter `score`", || {
            entries.try_recv() == Ok(())
        })
        .await;
        assert_eq!(
            async_index.available_permits(),
            workers - 1,
            "a running search holds one permit"
        );

        search.abort();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        // Awaiting the aborted task guarantees that its future is dropped.
        let aborted = search
            .await
            .expect_err("an aborted search does not complete");
        assert!(aborted.is_cancelled(), "{aborted:?}");
        assert_eq!(
            async_index.available_permits(),
            workers - 1,
            "an aborted search keeps its permit while its judge is still running"
        );

        release
            .send(())
            .expect("the judge still waits for its release");
        // This wait's timeout pins the permit's return; a leaked permit never satisfies it.
        wait_for(WAIT, "the search to give its permit back", || {
            async_index.available_permits() == workers
        })
        .await;
    });
}

#[test]
fn a_panicking_judge_is_cancelled_and_releases_the_permit() {
    let directory = tempfile::tempdir().expect("temp dir");
    let async_index = Arc::new(AsyncIndex::new(open_index(directory.path())));
    let workers = async_index.index().query_workers();

    runtime().block_on(async {
        let index = Arc::clone(&async_index);
        let error = index
            .search(
                Arc::new(PanickingJudge),
                "anchor birthplace depicts",
                SearchOptions::default(),
            )
            .await
            .expect_err("a panicking judge fails the search");
        assert!(matches!(error, AsyncError::Cancelled), "{error:?}");
        assert_eq!(
            async_index.available_permits(),
            workers,
            "a cancelled search gives its permit back"
        );
    });
}

/// The two async entry points of `search`.
#[derive(Clone, Copy)]
enum Entry {
    /// [`AsyncIndex::search`], under the index's permits.
    Method,
    /// The free [`sag2::async_index::search`].
    Free,
}

const ENTRIES: [Entry; 2] = [Entry::Method, Entry::Free];

/// `search` through `entry`, as a caller runs it.
async fn search_via(
    entry: Entry,
    index: Arc<AsyncIndex>,
    judge: Arc<dyn Judge>,
) -> Result<SearchResult, AsyncError> {
    match entry {
        Entry::Method => {
            index
                .search(judge, "anchor birthplace depicts", SearchOptions::default())
                .await
        }
        Entry::Free => {
            sag2::async_index::search(
                Arc::clone(index.index()),
                judge,
                "anchor birthplace depicts".to_owned(),
                SearchOptions::default(),
            )
            .await
        }
    }
}

/// Aborts `search` and returns once its future is dropped, as a caller that
/// gave up leaves it.
async fn abort<T: std::fmt::Debug>(search: tokio::task::JoinHandle<T>) {
    search.abort();
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    // Awaiting the aborted task guarantees that its future is dropped.
    let aborted = search
        .await
        .expect_err("an abandoned search does not complete");
    assert!(aborted.is_cancelled(), "{aborted:?}");
}

/// How the round of a [`StoppableJudge`] ended before it answered.
#[derive(Default)]
enum RoundEnd {
    /// The round's handle was called.
    Stopped,
    /// The test let the round go on.
    #[default]
    Released,
}

/// What a [`StoppableJudge`] did, and the thread it did it on.
type Event = (&'static str, ThreadId);

/// A judge whose round blocks until its handle is called or the test
/// releases it: a stopped round ends the way a cancelled transport does,
/// `Err(JudgeError::Cancelled)`; a released one answers like the oracle, and
/// so does every round after it.  Its handle counts its calls, and every
/// `canceller`, `score` and `end_round` is recorded with its thread: what
/// the contract of [`Judge::canceller`] names.  Behind a gate, `canceller`
/// reports itself and waits, so the round's handle exists only once the test
/// lets it.
struct StoppableJudge {
    inner: BatchedJudge<OracleJudge>,
    /// Reports entering `score`.
    entered: mpsc::Sender<()>,
    /// What ended the round: the handle sends `Stopped`, the test `Released`.
    end: mpsc::Sender<RoundEnd>,
    ended: Mutex<mpsc::Receiver<RoundEnd>>,
    /// Set once the test released a round: from then on every round answers.
    answering: AtomicBool,
    calls: Arc<AtomicUsize>,
    events: Arc<Mutex<Vec<Event>>>,
    /// Whether `score` found the round already stopped.
    stopped_on_entry: Arc<AtomicBool>,
    /// The gate of `canceller`: it reports itself, then waits for the test.
    gate: Option<(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>)>,
}

impl StoppableJudge {
    fn record(&self, what: &'static str) {
        self.events
            .lock()
            .expect("events")
            .push((what, thread::current().id()));
    }
}

impl Judge for StoppableJudge {
    fn score(
        &self,
        query: &str,
        candidates: &[Candidate],
        evidence: &[Candidate],
        context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        self.record("score");
        let _ = self.entered.send(());
        if !self.answering.load(Ordering::SeqCst) {
            let ended = self.ended.lock().expect("round ends");
            // `try_recv` yields whatever a `send` put there, `Released`
            // included: a `Released` the test sent between `entered` and this
            // line is this round's end, and dropping it would leave the `recv`
            // below waiting for a second value that never comes.
            let first = ended.try_recv();
            let already_stopped = matches!(first, Ok(RoundEnd::Stopped));
            let end = match first {
                Ok(end) => end,
                Err(_) => ended.recv().unwrap_or_default(),
            };
            match end {
                RoundEnd::Stopped => {
                    self.stopped_on_entry
                        .store(already_stopped, Ordering::SeqCst);
                    return Err(JudgeError::Cancelled);
                }
                RoundEnd::Released => self.answering.store(true, Ordering::SeqCst),
            }
        }
        self.inner.score(query, candidates, evidence, context)
    }

    fn canceller(&self) -> Option<Canceller> {
        self.record("canceller");
        if let Some((obtaining, release)) = &self.gate {
            let _ = obtaining.send(());
            let _ = release.lock().expect("gate").recv();
        }
        let calls = Arc::clone(&self.calls);
        let end = self.end.clone();
        Some(Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let _ = end.send(RoundEnd::Stopped);
        }))
    }

    fn end_round(&self) {
        self.record("end_round");
    }
}

/// A [`StoppableJudge`] as a test holds it: the judge, its reports of
/// entering `score`, a release for a test that ends before the handle was
/// called, the count of calls, and the events with their threads.  Behind a
/// gate: the round's thread inside `canceller`, and what lets it out.
struct Stoppable {
    judge: Arc<dyn Judge>,
    entries: mpsc::Receiver<()>,
    release: mpsc::Sender<RoundEnd>,
    calls: Arc<AtomicUsize>,
    events: Arc<Mutex<Vec<Event>>>,
    stopped_on_entry: Arc<AtomicBool>,
    gate: Option<(mpsc::Receiver<()>, mpsc::Sender<()>)>,
}

impl Stoppable {
    fn new() -> Self {
        Self::built(false)
    }

    /// A judge whose round's handle exists only once the test lets `canceller`
    /// return.
    fn gated() -> Self {
        Self::built(true)
    }

    fn built(gated: bool) -> Self {
        let (entered, entries) = mpsc::channel();
        let (end, ended) = mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let events = Arc::new(Mutex::new(Vec::new()));
        let stopped_on_entry = Arc::new(AtomicBool::new(false));
        let (judge_gate, gate) = match gated {
            false => (None, None),
            true => {
                let (obtaining, obtained) = mpsc::channel();
                let (go, gone) = mpsc::channel();
                (Some((obtaining, Mutex::new(gone))), Some((obtained, go)))
            }
        };
        Stoppable {
            judge: Arc::new(StoppableJudge {
                inner: BatchedJudge::new(OracleJudge::new()),
                entered,
                end: end.clone(),
                ended: Mutex::new(ended),
                answering: AtomicBool::new(false),
                calls: Arc::clone(&calls),
                events: Arc::clone(&events),
                stopped_on_entry: Arc::clone(&stopped_on_entry),
                gate: judge_gate,
            }),
            entries,
            release: end,
            calls,
            events,
            stopped_on_entry,
            gate,
        }
    }
}

/// A judge whose searches complete, behind a canceller that counts its
/// calls.
struct CountedJudge {
    inner: BatchedJudge<OracleJudge>,
    calls: Arc<AtomicUsize>,
}

impl Judge for CountedJudge {
    fn score(
        &self,
        query: &str,
        candidates: &[Candidate],
        evidence: &[Candidate],
        context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        self.inner.score(query, candidates, evidence, context)
    }

    fn canceller(&self) -> Option<Canceller> {
        let calls = Arc::clone(&self.calls);
        Some(Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
        }))
    }
}

/// The names in `events`, in order.
fn whats(events: &[Event]) -> Vec<&'static str> {
    events.iter().map(|(what, _)| *what).collect()
}

#[test]
fn an_abandoned_search_calls_the_canceller_once() {
    let directory = tempfile::tempdir().expect("temp dir");
    let async_index = Arc::new(AsyncIndex::new(open_index(directory.path())));
    let caller = thread::current().id();

    for entry in ENTRIES {
        let stoppable = Stoppable::new();
        let calls = Arc::clone(&stoppable.calls);
        let events = Arc::clone(&stoppable.events);

        runtime().block_on(async {
            // Dropped however the block ends, before the runtime is.
            let _release_on_unwind = ReleaseOnDrop(stoppable.release.clone());
            let index = Arc::clone(&async_index);
            let judge = Arc::clone(&stoppable.judge);
            let search = tokio::spawn(async move { search_via(entry, index, judge).await });

            wait_for(WAIT, "the judge to enter `score`", || {
                stoppable.entries.try_recv() == Ok(())
            })
            .await;
            abort(search).await;
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "an abandoned search calls the handle exactly once"
            );
        });
        // The runtime's shutdown waited for the judge's round to end; the
        // handle was called no second time.
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "nothing after the drop calls the handle again"
        );
        // The contract of `Judge::canceller`: the handle is made on the
        // thread that runs the round, before the judge runs, and the round is
        // ended on that thread after — never on the caller's.
        let events = events.lock().expect("events").clone();
        let threads: Vec<ThreadId> = events.iter().map(|(_, thread)| *thread).collect();
        assert_eq!(
            whats(&events),
            ["canceller", "score", "end_round"],
            "{events:?}"
        );
        assert!(
            threads.iter().all(|thread| *thread == threads[0]),
            "the round ran on one thread: {events:?}"
        );
        assert_ne!(
            threads[0], caller,
            "the handle is not made on the caller's thread"
        );
    }
}

#[test]
fn an_abandoned_search_returns_the_permit_when_the_judge_stops() {
    let directory = tempfile::tempdir().expect("temp dir");
    let async_index = Arc::new(AsyncIndex::new(open_index(directory.path())));
    let workers = async_index.index().query_workers();
    let stoppable = Stoppable::new();

    runtime().block_on(async {
        // Dropped however the block ends, before the runtime is.
        let _release_on_unwind = ReleaseOnDrop(stoppable.release.clone());
        let index = Arc::clone(&async_index);
        let judge = Arc::clone(&stoppable.judge);
        let search = tokio::spawn(async move { search_via(Entry::Method, index, judge).await });

        wait_for(WAIT, "the judge to enter `score`", || {
            stoppable.entries.try_recv() == Ok(())
        })
        .await;
        assert_eq!(
            async_index.available_permits(),
            workers - 1,
            "a running search holds one permit"
        );

        abort(search).await;

        // Nothing is released here: the judge stops once its handle is
        // called, so the blocking task ends.  This wait's timeout pins the
        // permit's return; a leaked permit never satisfies it.
        wait_for(WAIT, "the abandoned search to give its permit back", || {
            async_index.available_permits() == workers
        })
        .await;
    });
}

#[test]
fn a_round_starting_after_its_search_was_abandoned_is_cancelled_at_once() {
    let directory = tempfile::tempdir().expect("temp dir");
    let async_index = Arc::new(AsyncIndex::new(open_index(directory.path())));
    let workers = async_index.index().query_workers();
    let mut stoppable = Stoppable::gated();
    let calls = Arc::clone(&stoppable.calls);
    let (obtained, go) = stoppable.gate.take().expect("the gate");

    runtime().block_on(async {
        // Dropped however the block ends: neither the round nor its gate
        // outlives the block.
        let _release_on_unwind = (
            ReleaseOnDrop(stoppable.release.clone()),
            ReleaseOnDrop(go.clone()),
        );
        let index = Arc::clone(&async_index);
        let judge = Arc::clone(&stoppable.judge);
        let search = tokio::spawn(async move { search_via(Entry::Method, index, judge).await });

        // The round's thread is inside `canceller`: no handle exists yet.
        wait_for(WAIT, "the round's thread to reach `canceller`", || {
            obtained.try_recv() == Ok(())
        })
        .await;
        abort(search).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no handle exists yet, so nothing was called"
        );

        // The handle comes to exist after the caller gave up.
        go.send(())
            .expect("the round's thread still waits for the gate");
        wait_for(WAIT, "the judge to enter `score`", || {
            stoppable.entries.try_recv() == Ok(())
        })
        .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the handle is called once, the moment it exists"
        );
        // Nothing keeps the round: the judge found it cancelled and ended
        // it at once.
        wait_for(WAIT, "the abandoned search to give its permit back", || {
            async_index.available_permits() == workers
        })
        .await;
        assert!(
            stoppable.stopped_on_entry.load(Ordering::SeqCst),
            "the judge found its round cancelled: it ends at once with `Cancelled`"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "nothing after the drop calls the handle again"
        );
    });
}

#[test]
fn an_abandoned_search_leaves_the_judge_usable() {
    let directory = tempfile::tempdir().expect("temp dir");
    let async_index = Arc::new(AsyncIndex::new(open_index(directory.path())));
    let workers = async_index.index().query_workers();
    let stoppable = Stoppable::new();
    let calls = Arc::clone(&stoppable.calls);

    runtime().block_on(async {
        let _release_on_unwind = ReleaseOnDrop(stoppable.release.clone());
        let index = Arc::clone(&async_index);
        let judge = Arc::clone(&stoppable.judge);
        let first = tokio::spawn(async move { search_via(Entry::Method, index, judge).await });
        wait_for(WAIT, "the judge to enter `score`", || {
            stoppable.entries.try_recv() == Ok(())
        })
        .await;
        abort(first).await;
        wait_for(WAIT, "the abandoned search to give its permit back", || {
            async_index.available_permits() == workers
        })
        .await;

        // The same judge, a new round: nobody cancels it, and the test lets
        // it go.
        let index = Arc::clone(&async_index);
        let judge = Arc::clone(&stoppable.judge);
        let second = tokio::spawn(async move { search_via(Entry::Method, index, judge).await });
        wait_for(WAIT, "the second search's judge to enter `score`", || {
            stoppable.entries.try_recv() == Ok(())
        })
        .await;
        stoppable
            .release
            .send(RoundEnd::Released)
            .expect("the second round waits for the test");
        let result = second
            .await
            .expect("the second search's task")
            .expect("the same judge serves the next search");
        assert!(!result.candidates.is_empty());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "only the abandoned round's handle was called"
        );
        // Each search opened its own round and ended it.
        let events = stoppable.events.lock().expect("events");
        let names = whats(&events);
        assert_eq!(
            &names[..3],
            ["canceller", "score", "end_round"],
            "{events:?}"
        );
        assert_eq!(names.last(), Some(&"end_round"), "{events:?}");
        assert_eq!(names.iter().filter(|name| **name == "canceller").count(), 2);
        assert_eq!(names.iter().filter(|name| **name == "end_round").count(), 2);
    });
}

#[test]
fn a_completed_search_does_not_call_the_canceller() {
    let directory = tempfile::tempdir().expect("temp dir");
    let async_index = Arc::new(AsyncIndex::new(open_index(directory.path())));
    let calls = Arc::new(AtomicUsize::new(0));
    let judge: Arc<dyn Judge> = Arc::new(CountedJudge {
        inner: BatchedJudge::new(OracleJudge::new()),
        calls: Arc::clone(&calls),
    });

    runtime().block_on(async {
        for entry in ENTRIES {
            let result = search_via(entry, Arc::clone(&async_index), Arc::clone(&judge))
                .await
                .expect("the search completes");
            assert!(!result.candidates.is_empty());
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "a completed search does not call the handle"
            );
        }
    });
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "nothing after a completed search calls the handle"
    );
}
