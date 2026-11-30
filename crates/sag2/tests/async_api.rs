//! The async wrappers must agree with the synchronous API, must apply
//! backpressure at the index's query-worker count and must hold a call's
//! permit until its blocking task ends, whether the caller dropped the future
//! or the task failed.

#![cfg(all(feature = "async", feature = "tiktoken"))]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_core::future::Future;
use sag2::{
    AsyncError, AsyncIndex, BatchedJudge, Canceller, Candidate, CorpusIndex, Document,
    IndexOptions, Judge, JudgeError, OracleJudge, Profile, RebuildPolicy, RoundUsage,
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
            dictionary_dir: None,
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
struct ReleaseOnDrop(mpsc::Sender<()>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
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

/// A judge whose round blocks until its canceller is called or the test
/// releases it, then ends the round the way a transport whose channel was
/// latched does: `Err(JudgeError::Cancelled)`.  Its canceller counts its
/// calls.
struct StoppableJudge {
    entered: mpsc::Sender<()>,
    stop: mpsc::Sender<()>,
    stopped: Mutex<mpsc::Receiver<()>>,
    calls: Arc<AtomicUsize>,
}

impl Judge for StoppableJudge {
    fn score(
        &self,
        _query: &str,
        _candidates: &[Candidate],
        _evidence: &[Candidate],
        _context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        let _ = self.entered.send(());
        let _ = self.stopped.lock().expect("stop receiver").recv();
        Err(JudgeError::Cancelled)
    }

    fn canceller(&self) -> Option<Canceller> {
        let calls = Arc::clone(&self.calls);
        let stop = self.stop.clone();
        Some(Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let _ = stop.send(());
        }))
    }
}

/// A [`StoppableJudge`] as a test holds it: the judge, its reports of
/// entering `score`, a release for a test that ends before the canceller was
/// called, and how often the canceller was called.
struct Stoppable {
    judge: Arc<dyn Judge>,
    entries: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    calls: Arc<AtomicUsize>,
}

impl Stoppable {
    fn new() -> Self {
        let (entered, entries) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        Stoppable {
            judge: Arc::new(StoppableJudge {
                entered,
                stop: stop.clone(),
                stopped: Mutex::new(stopped),
                calls: Arc::clone(&calls),
            }),
            entries,
            release: stop,
            calls,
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

#[test]
fn an_abandoned_search_calls_the_canceller_once() {
    let directory = tempfile::tempdir().expect("temp dir");
    let async_index = Arc::new(AsyncIndex::new(open_index(directory.path())));

    for entry in ENTRIES {
        let stoppable = Stoppable::new();
        let calls = Arc::clone(&stoppable.calls);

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
                "an abandoned search calls the canceller exactly once"
            );
        });
        // The runtime's shutdown waited for the judge's round to end; the
        // handle was called no second time.
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "nothing after the drop calls the canceller again"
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

        // Nothing is released here: the judge stops once its canceller is
        // called, so the blocking task ends.  This wait's timeout pins the
        // permit's return; a leaked permit never satisfies it.
        wait_for(WAIT, "the abandoned search to give its permit back", || {
            async_index.available_permits() == workers
        })
        .await;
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
                "a completed search does not call the canceller"
            );
        }
    });
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "nothing after a completed search calls the canceller"
    );
}
