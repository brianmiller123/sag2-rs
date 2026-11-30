//! The cancel channel: what a latched [`Cancel`] ends, when, and that the
//! handle a transport hands out latches the same channel.

mod common;

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::{payload, Delays, MockServer, Scratch, Step, JUDGE_RESPONSE, KEY, PATIENCE};
use sag2::{BatchedJudge, Judge, JudgeError, Transport};
use sag2_http::{Cancel, HttpTransport, RequestJournal};

/// Latches once the server has received `requests` requests and `settle` has
/// passed after that: `cancel` is the channel's [`Cancel::cancel`] or the
/// handle a transport's [`Transport::canceller`] returns.
fn cancel_after(
    server: Arc<MockServer>,
    requests: usize,
    settle: Duration,
    cancel: impl Fn() + Send + 'static,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        wait_for(
            PATIENCE,
            &format!("the server to receive {requests} requests"),
            || server.requests().len() >= requests,
        );
        std::thread::sleep(settle);
        cancel();
    })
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

    cancelling.join().expect("the cancelling thread");
    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert_eq!(server.requests().len(), 3, "no fourth attempt was sent");
    // The delays after the first two attempts (1 s and 2 s) ran in full; the
    // one after the third (4 s) did not.
    assert!(elapsed >= Duration::from_secs(3), "{elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(6),
        "the delay after the third attempt was not cut: {elapsed:?}"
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

    cancelling.join().expect("the cancelling thread");
    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert_eq!(server.requests().len(), 3, "no fourth attempt was sent");
    // The delays after the first two attempts (1 s and 2 s) ran in full; the
    // one after the third (4 s) did not.
    assert!(elapsed >= Duration::from_secs(3), "{elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(6),
        "the delay after the third attempt was not cut: {elapsed:?}"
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
