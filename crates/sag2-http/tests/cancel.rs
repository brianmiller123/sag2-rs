//! The cancel channel: what a latched [`Cancel`] ends and when, and the
//! handle a transport hands out for one round on one thread.

mod common;

use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::{payload, Delays, MockServer, Scratch, Step, JUDGE_RESPONSE, KEY, PATIENCE};
use sag2::{
    AsyncIndex, BatchedJudge, Canceller, CorpusIndex, Document, IndexOptions, Judge, JudgeError,
    Payload, Profile, RebuildPolicy, Response, SearchOptions, Transport,
};
use sag2_http::{Cancel, HttpTransport, RequestJournal};

/// Latches once the server has received `requests` requests and `settle` has
/// passed after that: `cancel` is the channel's [`Cancel::cancel`] or the
/// handle a transport's [`Transport::canceller`] returns.  Returns the
/// moment the latch was set: a loaded runner may wake this thread late, and
/// the tests compare the request's end against the latch, not against the
/// schedule they hoped for.
fn cancel_after(
    server: Arc<MockServer>,
    requests: usize,
    settle: Duration,
    cancel: impl Fn() + Send + 'static,
) -> JoinHandle<Instant> {
    std::thread::spawn(move || {
        wait_for(
            PATIENCE,
            &format!("the server to receive {requests} requests"),
            || server.requests().len() >= requests,
        );
        std::thread::sleep(settle);
        cancel();
        Instant::now()
    })
}

/// How long the request kept running after the latch: the cut is this small
/// however late the cancelling thread itself woke.
fn after_latch(started: Instant, latched: Instant, elapsed: Duration) -> Duration {
    elapsed.saturating_sub(latched.saturating_duration_since(started))
}

/// Yields until `condition` holds; fails the test after `limit`.
fn wait_for(limit: Duration, what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + limit;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_cancel_after_an_attempt_ends_the_loop_before_the_next_one() {
    let server = MockServer::start();
    for _ in 0..6 {
        server.push(Step::respond(499, ""));
    }
    let cancel = Cancel::new();
    let delays = Delays::default();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_cancel(cancel.clone())
        .with_sleeper(delays.sleeper());

    let mut records = 0;
    let error = transport
        .request_observed(&payload(), &mut |record| {
            records += 1;
            if record.attempt == 3 {
                cancel.cancel();
            }
            Ok(())
        })
        .expect_err("a cancelled request has no response");

    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert_eq!(records, 3, "the cancel cut no attempt short");
    assert_eq!(server.requests().len(), 3, "no fourth attempt was sent");
}

#[test]
fn a_cancel_during_a_delay_returns_before_the_delay_ends() {
    let server = Arc::new(MockServer::start());
    for _ in 0..6 {
        server.push(Step::respond(499, ""));
    }
    let cancel = Cancel::new();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_cancel(cancel.clone());
    let cancelling = cancel_after(
        Arc::clone(&server),
        3,
        Duration::from_millis(100),
        move || cancel.cancel(),
    );

    let started = Instant::now();
    let error = transport
        .request(&payload())
        .expect_err("a cancelled request has no response");
    let elapsed = started.elapsed();

    let latched = cancelling.join().expect("the cancelling thread");
    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert_eq!(server.requests().len(), 3, "no fourth attempt was sent");
    // The delays after the first two attempts (1 s and 2 s) ran in full; the
    // one after the third (4 s) did not.
    assert!(elapsed >= Duration::from_secs(3), "{elapsed:?}");
    assert!(
        after_latch(started, latched, elapsed) < Duration::from_secs(2),
        "the delay after the third attempt was not cut: {elapsed:?} elapsed, \
         {latched:?} the latch"
    );
}

#[test]
fn a_cancel_set_after_the_engine_is_built_cuts_the_next_delay() {
    let server = Arc::new(MockServer::start());
    // The first request builds the transport's engine; `with_cancel` comes
    // afterwards, so the engine already holds the sleeper.
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE).expect("transport");
    transport.request(&payload()).expect("the warm-up request");

    let cancel = Cancel::new();
    let transport = transport.with_cancel(cancel.clone());
    // Two 429s: the real backoffs after them are 1 s and 2 s.
    server.push(Step::respond(429, "later"));
    server.push(Step::respond(429, "later"));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let cancelling = cancel_after(
        Arc::clone(&server),
        3,
        Duration::from_millis(100),
        move || cancel.cancel(),
    );

    let started = Instant::now();
    let error = transport
        .request(&payload())
        .expect_err("the channel set after the engine was built was ignored");
    let elapsed = started.elapsed();

    cancelling.join().expect("the cancelling thread");
    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert_eq!(server.requests().len(), 3, "no third attempt was sent");
    assert!(
        elapsed < Duration::from_secs(2),
        "the 2 s delay after the second 429 was not cut: {elapsed:?}"
    );
}

#[test]
fn a_cancel_while_a_request_is_in_flight_leaves_nothing_in_flight() {
    let server = Arc::new(MockServer::start());
    server.push(Step::Hold);
    server.push(Step::Hold);
    let cancel = Cancel::new();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_cancel(cancel.clone());
    let cancelling = cancel_after(Arc::clone(&server), 1, Duration::ZERO, move || {
        cancel.cancel()
    });

    let started = Instant::now();
    let error = transport
        .request(&payload())
        .expect_err("a cancelled request has no response");
    let elapsed = started.elapsed();

    cancelling.join().expect("the cancelling thread");
    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert!(
        elapsed < Duration::from_secs(10),
        "the cancel did not cut the {PATIENCE:?} wait: {elapsed:?}"
    );
    // The transport drops its runtime before it returns, so the server sees
    // the close within a few of its ticks.
    wait_for(
        Duration::from_secs(5),
        "the transport to close its connection",
        || server.open_connections() == 0,
    );
}

#[test]
fn a_cancel_signalled_beforehand_sends_nothing() {
    let server = MockServer::start();
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let cancel = Cancel::new();
    cancel.cancel();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_cancel(cancel);

    let error = transport
        .request(&payload())
        .expect_err("a cancelled request has no response");

    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert!(server.requests().is_empty());
}

#[test]
fn a_round_latched_before_its_first_request_ends_it_at_once() {
    let server = MockServer::start();
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE).expect("transport");
    let handle = transport
        .canceller()
        .expect("the HTTP transport hands a handle on");
    handle();

    let error = transport
        .request(&payload())
        .expect_err("a round latched beforehand ends its first request");

    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert!(
        server.requests().is_empty(),
        "the latched round sent nothing"
    );
    transport.end_round();
}

#[test]
fn a_transport_without_the_channel_is_not_stopped_by_another_cancel() {
    let server = MockServer::start();
    server.push(Step::respond(499, ""));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    Cancel::new().cancel();
    let delays = Delays::default();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_sleeper(delays.sleeper());

    let response = transport
        .request(&payload())
        .expect("the 200 ends the loop");

    assert_eq!(response.http_attempts, Some(2));
}

/// A [`BatchedJudge`] over the journal over a transport built with a fresh
/// channel: the stack whose judge passes the transport's handle on through
/// both wrappers.
fn judged_journal(server: &MockServer, scratch: &Scratch) -> BatchedJudge<RequestJournal> {
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_cancel(Cancel::new());
    BatchedJudge::with_model(RequestJournal::new(scratch.path(), transport), "jev-1")
}

#[test]
fn a_canceller_during_a_delay_returns_before_the_delay_ends() {
    let server = Arc::new(MockServer::start());
    for _ in 0..6 {
        server.push(Step::respond(499, ""));
    }
    let scratch = Scratch::new("canceller-in-delay");
    let judge = judged_journal(&server, &scratch);
    let canceller = judge
        .canceller()
        .expect("the judge and the journal pass their transport's canceller on");
    let cancelling = cancel_after(
        Arc::clone(&server),
        3,
        Duration::from_millis(100),
        move || canceller(),
    );

    let started = Instant::now();
    let error = judge
        .transport()
        .request(&payload())
        .expect_err("a cancelled request has no response");
    let elapsed = started.elapsed();
    judge.end_round();

    let latched = cancelling.join().expect("the cancelling thread");
    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert_eq!(server.requests().len(), 3, "no fourth attempt was sent");
    // The delays after the first two attempts (1 s and 2 s) ran in full; the
    // one after the third (4 s) did not.
    assert!(elapsed >= Duration::from_secs(3), "{elapsed:?}");
    assert!(
        after_latch(started, latched, elapsed) < Duration::from_secs(2),
        "the delay after the third attempt was not cut: {elapsed:?} elapsed, \
         {latched:?} the latch"
    );
}

#[test]
fn a_canceller_while_a_request_is_in_flight_leaves_nothing_in_flight() {
    let server = Arc::new(MockServer::start());
    server.push(Step::Hold);
    server.push(Step::Hold);
    let scratch = Scratch::new("canceller-in-flight");
    let judge = judged_journal(&server, &scratch);
    let canceller = judge
        .canceller()
        .expect("the judge and the journal pass their transport's canceller on");
    let cancelling = cancel_after(Arc::clone(&server), 1, Duration::ZERO, move || canceller());

    let started = Instant::now();
    let error = judge
        .transport()
        .request(&payload())
        .expect_err("a cancelled request has no response");
    let elapsed = started.elapsed();
    judge.end_round();

    cancelling.join().expect("the cancelling thread");
    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert!(
        elapsed < Duration::from_secs(10),
        "the canceller did not cut the {PATIENCE:?} wait: {elapsed:?}"
    );
    // The transport drops its runtime before it returns, so the server sees
    // the close within a few of its ticks.
    wait_for(
        Duration::from_secs(5),
        "the transport to close its connection",
        || server.open_connections() == 0,
    );
}

/// A payload of another digest than [`payload`]'s, so that the journal sends
/// it instead of replaying the first payload's record.
fn other_payload() -> Payload {
    Payload {
        model: "jev-2".to_owned(),
        ..payload()
    }
}

/// One round of `judge` on the calling thread: its handle, and the result of
/// the request made under it.
fn round(
    judge: &BatchedJudge<RequestJournal>,
    payload: &Payload,
) -> (Canceller, Result<Response, JudgeError>) {
    let handle = judge
        .canceller()
        .expect("the judge and the journal pass the transport's handle on");
    let result = judge.transport().request(payload);
    judge.end_round();
    (handle, result)
}

#[test]
fn an_abandoned_round_leaves_the_transport_usable() {
    let server = Arc::new(MockServer::start());
    server.push(Step::Hold);
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let scratch = Scratch::new("abandoned-then-next");
    let judge = judged_journal(&server, &scratch);
    let first = judge
        .canceller()
        .expect("the judge and the journal pass the transport's handle on");
    let cancelling = cancel_after(Arc::clone(&server), 1, Duration::ZERO, move || first());

    let error = judge
        .transport()
        .request(&payload())
        .expect_err("an abandoned round ends cancelled");
    judge.end_round();
    cancelling.join().expect("the cancelling thread");
    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");

    // The next round on the same judge: the handle reached its round alone.
    let (_, answered) = round(&judge, &other_payload());
    assert_eq!(
        answered
            .expect("the same judge serves the next round")
            .http_attempts,
        Some(1)
    );
    assert_eq!(server.requests().len(), 2, "each round sent its request");
}

#[test]
fn two_rounds_on_one_thread_do_not_share_a_canceller() {
    let server = MockServer::start();
    server.push(Step::respond(200, JUDGE_RESPONSE));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let scratch = Scratch::new("two-rounds");
    let judge = judged_journal(&server, &scratch);

    let (first, answered) = round(&judge, &payload());
    answered.expect("the first round's answer");
    // The first round ended: its handle reaches nothing from here on.  The
    // proof rests on a request listening to every open round on its thread,
    // not the top of the stack: a latched round a missed `end_round` left
    // under a later one must still end that later round's request.
    first();
    let (_, answered) = round(&judge, &other_payload());

    assert_eq!(
        answered
            .expect("the second round is its own, not the first")
            .http_attempts,
        Some(1)
    );
    assert_eq!(server.requests().len(), 2, "each round sent its request");
}

/// Rounds do not nest on a thread here: a wrapper that hands `canceller` on
/// without `end_round` leaves its round open, and the next `canceller` on
/// that thread refuses it in a debug build.  The refusal is caught, the open
/// round ended and the panic resumed, so nothing stays on the thread for a
/// later test that shares it.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "a round is already open on this thread")]
fn a_second_round_on_one_thread_is_refused_in_debug() {
    let server = MockServer::start();
    let scratch = Scratch::new("second-round");
    let judge = judged_journal(&server, &scratch);
    let first = judge
        .canceller()
        .expect("the judge and the journal pass their transport's handle on");
    drop(first);

    let Err(refusal) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        judge
            .canceller()
            .expect("a second round on one thread is refused before this line");
    })) else {
        unreachable!("a second round on one thread is refused in a debug build");
    };
    judge.end_round();
    std::panic::resume_unwind(refusal);
}

#[test]
fn a_round_in_flight_is_not_cancelled_by_another_round_abandoned() {
    let server = Arc::new(MockServer::start());
    server.push(Step::Hold);
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let scratch = Scratch::new("two-threads");
    let judge = judged_journal(&server, &scratch);
    let (obtained, handles) = mpsc::channel();
    let (finished, results) = mpsc::channel();

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let handle = judge
                .canceller()
                .expect("the judge and the journal pass the transport's handle on");
            obtained.send(handle).expect("the test takes the handle");
            finished
                .send(judge.transport().request(&payload()))
                .expect("the test takes the result");
            judge.end_round();
        });
        let abandoned = handles.recv().expect("the abandoned round's handle");
        wait_for(
            PATIENCE,
            "the server to receive the abandoned round's request",
            || !server.requests().is_empty(),
        );

        scope.spawn(|| {
            finished
                .send(round(&judge, &other_payload()).1)
                .expect("the test takes the result");
        });
        let abandoned_at = Instant::now();
        abandoned();
        let ended = [
            results.recv_timeout(PATIENCE).expect("a round ends"),
            results
                .recv_timeout(PATIENCE)
                .expect("the other round ends"),
        ];

        assert_eq!(
            ended
                .iter()
                .filter(|result| matches!(result, Err(JudgeError::Cancelled)))
                .count(),
            1,
            "the abandoned round alone ends cancelled: {ended:?}"
        );
        let response = ended
            .into_iter()
            .find_map(|result| result.ok())
            .expect("the other round completes");
        assert_eq!(response.http_attempts, Some(1));
        assert_eq!(response.model, "jev-1", "the answer is the other round's");
        // Bound: both rounds end within 10 s of the handle's call; the held
        // request's own timeout is PATIENCE, 30 s.
        let elapsed = abandoned_at.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "a round outlived the abandoned one's cancellation: {elapsed:?}"
        );
    });
    assert_eq!(server.requests().len(), 2, "each round sent its request");
}

/// The fixture of `sag2`'s `tests/async_api.rs`: five passages, one per
/// title.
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

/// An index of [`corpus`] under `directory`, as `sag2`'s `tests/async_api.rs`
/// builds one.
fn open_index(directory: &Path) -> CorpusIndex {
    CorpusIndex::open(
        &directory.join("async.sqlite"),
        &corpus(),
        "fixture",
        IndexOptions {
            chunk_chars: 2200,
            index_workers: 1,
            source_dir: None,
            profile: Profile::Sag2ZhV1,
            chunk_profile: Default::default(),
            dictionary_dir: None,
            incremental: false,
            rebuild: RebuildPolicy::Always,
            force: false,
        },
    )
    .expect("build the fixture index")
    .0
}

/// Yields until `condition` holds; fails the test after `limit`.  The blocking
/// pool does the work; the runtime's thread only waits.
async fn yield_until(limit: Duration, what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + limit;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::task::yield_now().await;
    }
}

#[test]
fn an_abandoned_search_leaves_the_judge_usable() {
    let server = Arc::new(MockServer::start());
    // The first search's request is held; every later one is answered from
    // its own payload.
    server.push(Step::Hold);
    for _ in 0..16 {
        server.push(Step::echo());
    }
    let scratch = Scratch::new("judge-usable");
    let index = Arc::new(AsyncIndex::new(open_index(scratch.path())));
    let workers = index.index().query_workers();
    let judge: Arc<dyn Judge> = Arc::new(judged_journal(&server, &scratch));
    let query = "anchor birthplace depicts";

    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime")
        .block_on(async {
            let first = {
                let index = Arc::clone(&index);
                let judge = Arc::clone(&judge);
                tokio::spawn(
                    async move { index.search(judge, query, SearchOptions::default()).await },
                )
            };
            yield_until(
                PATIENCE,
                "the server to receive the first search's request",
                || !server.requests().is_empty(),
            )
            .await;
            first.abort();
            let aborted = first
                .await
                .expect_err("an abandoned search does not complete");
            assert!(aborted.is_cancelled(), "{aborted:?}");
            let abandoned_at = Instant::now();
            yield_until(
                PATIENCE,
                "the abandoned search to give its permit back",
                || index.available_permits() == workers,
            )
            .await;
            // Bound: the held request's own timeout is PATIENCE, 30 s; the
            // round must end long before it.
            let elapsed = abandoned_at.elapsed();
            assert!(
                elapsed < Duration::from_secs(10),
                "the abandoned round did not end at once: {elapsed:?}"
            );

            let second = {
                let index = Arc::clone(&index);
                let judge = Arc::clone(&judge);
                tokio::spawn(
                    async move { index.search(judge, query, SearchOptions::default()).await },
                )
            };
            let result = second
                .await
                .expect("the second search's task")
                .expect("the same judge serves the next search");
            assert!(!result.candidates.is_empty());
            assert!(
                server.requests().len() >= 2,
                "the second search was sent, not answered by a latch"
            );
        });
}
