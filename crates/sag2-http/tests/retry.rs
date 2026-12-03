//! The retry matrix: what is retried, how often, after which delays.

mod common;

use std::time::{Duration, Instant};

use common::{counts, payload, secs, Delays, MockServer, Step, JUDGE_RESPONSE, KEY, PATIENCE};
use sag2::{JudgeError, Transport, TransportKind};
use sag2_http::{HttpTransport, JudgeConfig};

/// A transport at `server` whose delays are recorded instead of slept.
fn recording(server: &MockServer, delays: &Delays) -> HttpTransport {
    HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_sleeper(delays.sleeper())
}

#[test]
fn a_499_is_retried_without_limit_and_only_counted() {
    let server = MockServer::start();
    for _ in 0..4 {
        server.push(Step::respond(499, ""));
    }
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();

    let response = recording(&server, &delays)
        .request(&payload())
        .expect("the 200 ends the loop");

    assert_eq!(response.http_attempts, Some(5));
    assert_eq!(
        counts(&response.failed_attempts),
        [("http_499".to_owned(), 4)]
    );
    assert_eq!(delays.take(), secs(&[1, 2, 4, 8]));
    assert_eq!(server.requests().len(), 5);
}

#[test]
fn two_499s_are_followed_by_success_on_the_third_attempt() {
    let server = MockServer::start();
    server.push(Step::respond(499, ""));
    server.push(Step::respond(499, ""));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();

    let response = recording(&server, &delays)
        .request(&payload())
        .expect("the 200 ends the loop");

    assert_eq!(response.http_attempts, Some(3));
    assert_eq!(
        counts(&response.failed_attempts),
        [("http_499".to_owned(), 2)]
    );
    assert_eq!(delays.take(), secs(&[1, 2]));
}

#[test]
fn each_limited_status_is_retried_three_times() {
    for status in [408, 429, 500, 502, 503, 504] {
        let server = MockServer::start();
        for _ in 0..3 {
            server.push(Step::respond(status, "busy"));
        }
        server.push(Step::respond(status, "busy").with_header("Retry-After", "7"));
        let delays = Delays::default();

        let error = recording(&server, &delays)
            .request(&payload())
            .err()
            .unwrap_or_else(|| panic!("{status} four times is not a success"));

        let (seen, attempt, retry_after) = match error {
            JudgeError::Retryable {
                status,
                attempt,
                retry_after,
            } => (status, attempt, retry_after),
            other => panic!("{status} four times is still retryable: {other:?}"),
        };
        assert_eq!(seen, status);
        assert_eq!(
            attempt, 4,
            "{status}: three limited retries, then the fourth attempt"
        );
        assert_eq!(
            retry_after,
            Some(Duration::from_secs(7)),
            "{status}: Retry-After is reported"
        );
        assert_eq!(
            delays.take(),
            secs(&[1, 2, 4]),
            "{status}: no delay after the last failure"
        );
        assert_eq!(server.requests().len(), 4);
    }
}

#[test]
fn a_closed_connection_is_retried_three_times() {
    let server = MockServer::start();
    for _ in 0..4 {
        server.push(Step::Close);
    }
    let delays = Delays::default();

    let error = recording(&server, &delays)
        .request(&payload())
        .expect_err("four closed connections are not a success");

    match error {
        JudgeError::Transport { kind, attempt } => {
            assert!(matches!(kind, TransportKind::Connection), "{kind:?}");
            assert_eq!(attempt, 4);
        }
        other => panic!("a closed connection is a transport failure: {other:?}"),
    }
    assert_eq!(delays.take(), secs(&[1, 2, 4]));
    assert_eq!(server.requests().len(), 4);
}

#[test]
fn an_unanswered_connection_times_out_on_every_attempt() {
    let server = MockServer::start();
    for _ in 0..4 {
        server.push(Step::Hold);
    }
    let delays = Delays::default();
    let transport = HttpTransport::new(&server.url(), KEY, Duration::from_millis(200))
        .expect("transport")
        .with_sleeper(delays.sleeper());

    let error = transport.request(&payload()).expect_err("no answer");

    match error {
        JudgeError::Transport { kind, attempt } => {
            assert!(matches!(kind, TransportKind::Timeout), "{kind:?}");
            assert_eq!(attempt, 4);
        }
        other => panic!("an unanswered connection times out: {other:?}"),
    }
    assert_eq!(delays.take(), secs(&[1, 2, 4]));
    assert_eq!(
        server.requests().len(),
        4,
        "every attempt reached the server"
    );
}

#[test]
fn a_body_that_stalls_past_the_timeout_is_counted_and_retried_as_a_timeout() {
    let server = MockServer::start();
    // The head and the first bytes of the body arrive; the rest is held back
    // for longer than the attempt's timeout.
    server.push(Step::stall(
        200,
        JUDGE_RESPONSE,
        24,
        Duration::from_millis(500),
    ));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();
    let transport = HttpTransport::new(&server.url(), KEY, Duration::from_millis(200))
        .expect("transport")
        .with_sleeper(delays.sleeper());

    let response = transport
        .request(&payload())
        .expect("the 200 ends the loop");

    assert_eq!(response.http_attempts, Some(2));
    assert_eq!(
        counts(&response.failed_attempts),
        [("timeout".to_owned(), 1)]
    );
    assert_eq!(delays.take(), secs(&[1]));
    assert_eq!(
        server.requests().len(),
        2,
        "the stalled attempt was retried"
    );
}

#[test]
fn the_limited_budget_is_shared_by_statuses_and_connection_failures() {
    let server = MockServer::start();
    server.push(Step::respond(503, "busy"));
    for _ in 0..3 {
        server.push(Step::Close);
    }
    let delays = Delays::default();

    let error = recording(&server, &delays)
        .request(&payload())
        .expect_err("a closed connection is not a success");

    match error {
        JudgeError::Transport { kind, attempt } => {
            assert!(matches!(kind, TransportKind::Connection), "{kind:?}");
            assert_eq!(attempt, 4, "the 503 spent one of the three limited retries");
        }
        other => panic!("the fourth failure ends the request: {other:?}"),
    }
    assert_eq!(delays.take(), secs(&[1, 2, 4]));
}

#[test]
fn failures_are_counted_in_the_order_they_are_first_seen() {
    let server = MockServer::start();
    server.push(Step::respond(499, ""));
    server.push(Step::respond(503, "busy"));
    server.push(Step::respond(499, ""));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();

    let response = recording(&server, &delays)
        .request(&payload())
        .expect("the 200 ends the loop");

    assert_eq!(response.http_attempts, Some(4));
    assert_eq!(
        counts(&response.failed_attempts),
        [("http_499".to_owned(), 2), ("http_503".to_owned(), 1)]
    );
    assert_eq!(delays.take(), secs(&[1, 2, 4]));
}

#[test]
fn a_499_is_still_retried_once_the_limited_budget_is_spent() {
    let server = MockServer::start();
    for _ in 0..3 {
        server.push(Step::respond(503, "busy"));
    }
    for _ in 0..2 {
        server.push(Step::respond(499, ""));
    }
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();

    let response = recording(&server, &delays)
        .request(&payload())
        .expect("the 200 on the sixth attempt ends the loop");

    assert_eq!(response.http_attempts, Some(6));
    assert_eq!(
        counts(&response.failed_attempts),
        [("http_503".to_owned(), 3), ("http_499".to_owned(), 2)]
    );
    assert_eq!(delays.take(), secs(&[1, 2, 4, 8, 16]));
    assert_eq!(server.requests().len(), 6);
}

#[test]
fn a_499_does_not_spend_a_limited_retry() {
    let server = MockServer::start();
    for _ in 0..2 {
        server.push(Step::respond(499, ""));
    }
    for _ in 0..3 {
        server.push(Step::respond(503, "busy"));
    }
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();

    let response = recording(&server, &delays)
        .request(&payload())
        .expect("the 200 on the sixth attempt ends the loop");

    assert_eq!(response.http_attempts, Some(6));
    assert_eq!(
        counts(&response.failed_attempts),
        [("http_499".to_owned(), 2), ("http_503".to_owned(), 3)]
    );
    assert_eq!(delays.take(), secs(&[1, 2, 4, 8, 16]));
    assert_eq!(server.requests().len(), 6);
}

#[test]
fn the_backoff_is_one_two_four_eight_sixteen_then_thirty_seconds() {
    let server = MockServer::start();
    for _ in 0..6 {
        server.push(Step::respond(499, ""));
    }
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();

    let response = recording(&server, &delays)
        .request(&payload())
        .expect("the 200 ends the loop");

    assert_eq!(response.http_attempts, Some(7));
    assert_eq!(delays.take(), secs(&[1, 2, 4, 8, 16, 30]));
}

#[test]
fn a_retry_after_date_is_reported_as_the_time_left() {
    let server = MockServer::start();
    for _ in 0..3 {
        server.push(Step::respond(503, "busy"));
    }
    let an_hour_ahead =
        httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(3600));
    server.push(Step::respond(503, "busy").with_header("Retry-After", an_hour_ahead));
    let delays = Delays::default();

    let error = recording(&server, &delays)
        .request(&payload())
        .expect_err("503 four times is not a success");

    match error {
        JudgeError::Retryable { retry_after, .. } => {
            let retry_after = retry_after.expect("the last response carries Retry-After");
            assert!(
                (Duration::from_secs(3550)..=Duration::from_secs(3600)).contains(&retry_after),
                "an hour ahead, a moment ago: {retry_after:?}"
            );
        }
        other => panic!("503 four times is still retryable: {other:?}"),
    }
    assert_eq!(
        delays.take(),
        secs(&[1, 2, 4]),
        "Retry-After never changes the delay"
    );
}

#[test]
fn an_unreadable_retry_after_is_not_reported() {
    let server = MockServer::start();
    for _ in 0..3 {
        server.push(Step::respond(504, "busy"));
    }
    server.push(Step::respond(504, "busy").with_header("Retry-After", "soon"));
    let delays = Delays::default();

    let error = recording(&server, &delays)
        .request(&payload())
        .expect_err("504 four times is not a success");

    assert!(
        matches!(
            error,
            JudgeError::Retryable {
                retry_after: None,
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn a_total_deadline_stops_the_retries() {
    // One 503 would be retried after a one-second delay; the budget is shorter
    // than that, so the loop sleeps what is left and starts no second attempt.
    let server = MockServer::start();
    server.push(Step::respond(503, "busy"));
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_retry_total(Duration::from_millis(300));

    let started = Instant::now();
    let error = transport
        .request(&payload())
        .expect_err("the deadline ends the loop");

    assert!(
        matches!(error, JudgeError::Deadline { limit } if limit == Duration::from_millis(300)),
        "{error:?}"
    );
    assert_eq!(
        server.requests().len(),
        1,
        "no attempt starts after the budget is spent"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the deadline did not hang: {:?}",
        started.elapsed()
    );
}

#[test]
fn an_exhausted_total_deadline_sends_nothing() {
    let server = MockServer::start();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_retry_total(Duration::ZERO);

    let error = transport
        .request(&payload())
        .expect_err("a zero budget expires before the first attempt");

    assert!(
        matches!(error, JudgeError::Deadline { limit } if limit.is_zero()),
        "{error:?}"
    );
    assert!(server.requests().is_empty());
}

#[test]
fn the_config_retry_total_reaches_the_transport() {
    // The default budget would let the request start; the config's zero budget
    // must reach the transport and end it before the first attempt.
    let server = MockServer::start();
    let config = JudgeConfig {
        endpoint: server.url(),
        model: "jev-1".to_owned(),
        api_key: KEY.to_owned(),
        timeout: PATIENCE,
        retry_total: Duration::ZERO,
    };

    let error = config
        .transport()
        .expect("transport")
        .request(&payload())
        .expect_err("a zero budget expires before the first attempt");

    assert!(
        matches!(error, JudgeError::Deadline { limit } if limit.is_zero()),
        "{error:?}"
    );
    assert!(server.requests().is_empty(), "no attempt starts");
}
