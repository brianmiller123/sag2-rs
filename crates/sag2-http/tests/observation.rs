//! What `request_observed` reports about each attempt, and what becomes of a
//! response whose body is cut off.

mod common;

use std::time::Duration;

use common::{counts, payload, secs, Delays, MockServer, Step, JUDGE_RESPONSE, KEY, PATIENCE};
use sag2::{JudgeError, TransportKind};
use sag2_http::HttpTransport;

#[test]
fn every_attempt_is_reported_with_its_status_its_failure_its_time_and_a_redacted_body() {
    let server = MockServer::start();
    let timeout = Duration::from_millis(300);
    server.push(Step::respond(
        503,
        r#"{"error":"denied for t9-secret-key"}"#,
    ));
    server.push(Step::Hold);
    server.push(Step::Close);
    server.push(Step::respond(
        200,
        r#"{"model":"jev-1","answers":{},"echo":"t9-secret-key"}"#,
    ));
    let delays = Delays::default();
    let transport = HttpTransport::new(&server.url(), KEY, timeout)
        .expect("transport")
        .with_sleeper(delays.sleeper());

    let mut records = Vec::new();
    let response = transport
        .request_observed(&payload(), &mut |record| {
            records.push(record);
            Ok(())
        })
        .expect("the fourth attempt answers");

    assert_eq!(records.len(), 4, "one record per attempt");
    assert_eq!(
        records
            .iter()
            .map(|record| record.attempt)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    assert_eq!(
        records
            .iter()
            .map(|record| record.status)
            .collect::<Vec<_>>(),
        [Some(503), None, None, Some(200)]
    );
    assert!(records[0].error.is_none(), "{:?}", records[0].error);
    assert!(
        matches!(records[1].error, Some(TransportKind::Timeout)),
        "{:?}",
        records[1].error
    );
    assert!(
        matches!(records[2].error, Some(TransportKind::Connection)),
        "{:?}",
        records[2].error
    );
    assert!(records[3].error.is_none(), "{:?}", records[3].error);
    assert!(
        records[1].elapsed >= timeout,
        "a timed-out attempt lasts its timeout: {:?}",
        records[1].elapsed
    );
    assert_eq!(records[0].body, b"{\"error\":\"denied for <REDACTED>\"}");
    assert_eq!(records[1].body, b"");
    assert_eq!(records[2].body, b"");
    assert_eq!(
        records[3].body,
        br#"{"model":"jev-1","answers":{},"echo":"<REDACTED>"}"#
    );
    assert_eq!(
        counts(&response.failed_attempts),
        [
            ("http_503".to_owned(), 1),
            ("timeout".to_owned(), 1),
            ("connection".to_owned(), 1)
        ]
    );
    assert_eq!(response.http_attempts, Some(4));
    assert_eq!(delays.take(), secs(&[1, 2, 4]));
}

#[test]
fn a_retried_status_whose_body_is_cut_off_ends_the_request() {
    let server = MockServer::start();
    server.push(Step::truncate(503, "short", 100));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_sleeper(delays.sleeper());

    let mut records = Vec::new();
    let error = transport
        .request_observed(&payload(), &mut |record| {
            records.push(record);
            Ok(())
        })
        .expect_err("a cut-off body is not a response");

    match error {
        JudgeError::Transport { kind, attempt } => {
            assert!(matches!(kind, TransportKind::Connection), "{kind:?}");
            assert_eq!(attempt, 1);
        }
        other => panic!("the cut-off body ends the request: {other:?}"),
    }
    assert_eq!(records.len(), 1, "one attempt ended");
    assert_eq!(records[0].attempt, 1);
    assert_eq!(records[0].status, Some(503));
    assert!(
        matches!(records[0].error, Some(TransportKind::Connection)),
        "{:?}",
        records[0].error
    );
    assert!(records[0].body.is_empty(), "{:?}", records[0].body);
    assert!(
        delays.take().is_empty(),
        "no delay follows the attempt that ended the request"
    );
    assert_eq!(server.requests().len(), 1, "no second attempt was sent");
}

#[test]
fn a_success_whose_body_is_cut_off_ends_the_request() {
    let server = MockServer::start();
    server.push(Step::truncate(200, JUDGE_RESPONSE, 10));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_sleeper(delays.sleeper());

    let mut records = Vec::new();
    let error = transport
        .request_observed(&payload(), &mut |record| {
            records.push(record);
            Ok(())
        })
        .expect_err("a cut-off body is not a response");

    match error {
        JudgeError::Transport { kind, attempt } => {
            assert!(matches!(kind, TransportKind::Connection), "{kind:?}");
            assert_eq!(attempt, 1);
        }
        other => panic!("the cut-off body ends the request: {other:?}"),
    }
    assert_eq!(records.len(), 1, "one attempt ended");
    assert_eq!(records[0].attempt, 1);
    assert_eq!(records[0].status, Some(200));
    assert!(
        matches!(records[0].error, Some(TransportKind::Connection)),
        "{:?}",
        records[0].error
    );
    assert!(records[0].body.is_empty(), "{:?}", records[0].body);
    assert!(
        delays.take().is_empty(),
        "no delay follows the attempt that ended the request"
    );
    assert_eq!(server.requests().len(), 1, "no second attempt was sent");
}
