//! The endpoint, the request, and the responses that end a request for good.

mod common;

use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use common::{counts, payload, secs, Delays, MockServer, Step, JUDGE_RESPONSE, KEY, PATIENCE};
use sag2::{FatalReason, JudgeError, Transport};
use sag2_http::{ConfigError, HttpTransport};

#[test]
fn the_endpoint_gets_the_reference_suffix() {
    let cases = [
        ("", "/systemone"),
        ("/", "/systemone"),
        ("///", "/systemone"),
        ("/v1/", "/v1/systemone"),
        ("/decisions", "/decisions"),
        ("/decisions/", "/decisions"),
        ("/systemone/", "/systemone"),
    ];
    for (given, target) in cases {
        let server = MockServer::start();
        server.push(Step::respond(200, JUDGE_RESPONSE));
        let transport = HttpTransport::new(&format!("{}{given}", server.url()), KEY, PATIENCE)
            .expect("transport");

        transport
            .request(&payload())
            .expect("the response is decoded");

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "from {given:?}");
        assert_eq!(requests[0].target, target, "from {given:?}");
    }
}

#[test]
fn an_endpoint_that_is_not_an_http_url_is_refused() {
    let refused = [
        "jev.example",
        "jev.example/systemone",
        "ftp://jev.example",
        "https://jev.example:not-a-port",
        "",
    ];
    for given in refused {
        let error = HttpTransport::new(given, KEY, PATIENCE)
            .err()
            .unwrap_or_else(|| panic!("{given:?} is refused"));
        assert!(
            matches!(error, ConfigError::InvalidEndpoint { .. }),
            "{given:?}: {error:?}"
        );
    }
    let error = HttpTransport::new("https://jev.example", "s3cr3t-part\nof-the-key", PATIENCE)
        .expect_err("a header value cannot hold a newline");
    assert!(
        matches!(error, ConfigError::InvalidApiKey { .. }),
        "{error:?}"
    );
    let shown = format!("{error:?} {error}");
    assert!(
        !shown.contains("s3cr3t-part") && !shown.contains("of-the-key"),
        "{shown}"
    );
}

#[test]
fn a_json_response_is_decoded_from_one_request() {
    let server = MockServer::start();
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE).expect("transport");

    let response = transport
        .request(&payload())
        .expect("the response is decoded");

    assert_eq!(response.model, "jev-1");
    let answered: Vec<_> = response
        .answers
        .iter()
        .map(|(key, answer)| (key.as_str(), answer.question_type.as_str(), answer.noul))
        .collect();
    assert_eq!(
        answered,
        [("candidate_7", "noul", 0.75), ("candidate_9", "noul", 1.0)]
    );
    assert_eq!((response.input_tokens, response.output_tokens), (12, 34));
    assert_eq!(response.request_attempts, 1);
    assert_eq!(response.http_attempts, Some(1));
    assert!(response.failed_attempts.is_empty());

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(
        (request.method.as_str(), request.target.as_str()),
        ("POST", "/systemone")
    );
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(
        request.header("authorization"),
        Some("Bearer t9-secret-key")
    );
    assert_eq!(request.body, payload().to_bytes());
}

#[test]
fn an_endpoint_naming_its_path_is_posted_to_as_it_is() {
    let server = MockServer::start();
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let transport = HttpTransport::new(&format!("{}/decisions/", server.url()), KEY, PATIENCE)
        .expect("transport");

    transport
        .request(&payload())
        .expect("the response is decoded");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].target, "/decisions");
}

#[test]
fn a_json_media_type_with_parameters_or_a_subtype_is_read() {
    for content_type in [
        "application/json",
        "application/json; charset=utf-8",
        "APPLICATION/JSON",
        "application/problem+json",
    ] {
        let server = MockServer::start();
        server.push(Step::respond(200, JUDGE_RESPONSE).with_header("Content-Type", content_type));
        let transport = HttpTransport::new(&server.url(), KEY, PATIENCE).expect("transport");

        let model = match transport.request(&payload()) {
            Ok(response) => response.model,
            Err(error) => panic!("{content_type} is a JSON media type: {error:?}"),
        };

        assert_eq!(model, "jev-1", "with {content_type}");
    }
}

#[test]
fn other_statuses_end_the_request_after_one_attempt() {
    for status in [302, 304, 400, 401, 403, 404, 413, 422, 501] {
        let server = MockServer::start();
        server.push(Step::respond(status, "no"));
        let delays = Delays::default();
        let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
            .expect("transport")
            .with_sleeper(delays.sleeper());

        let error = transport
            .request(&payload())
            .err()
            .unwrap_or_else(|| panic!("{status} is not a success"));

        let seen = match error {
            JudgeError::Fatal {
                reason: FatalReason::Status { status },
            } => status,
            other => panic!("{status} ends the request: {other:?}"),
        };
        assert_eq!(seen, status);
        assert!(delays.take().is_empty(), "{status} is not retried");
        assert_eq!(server.requests().len(), 1, "{status} is not retried");
    }
}

#[test]
fn a_body_that_is_not_a_judge_response_ends_the_request() {
    let cases: [(&str, &str); 9] = [
        ("application/json", "not json"),
        ("application/json", "[]"),
        ("application/json", "{}"),
        ("application/json", r#"{"model":"jev-1"}"#),
        ("application/json", r#"{"answers":{}}"#),
        (
            "application/json",
            r#"{"model":"jev-1","answers":{"candidate_7":5}}"#,
        ),
        (
            "application/json",
            r#"{"model":"jev-1","answers":{},"usage":{"input_tokens":"12"}}"#,
        ),
        ("application/json", ""),
        ("text/plain", JUDGE_RESPONSE),
    ];
    for (content_type, body) in cases {
        let server = MockServer::start();
        server.push(Step::respond(200, body).with_header("Content-Type", content_type));
        let delays = Delays::default();
        let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
            .expect("transport")
            .with_sleeper(delays.sleeper());

        let error = transport
            .request(&payload())
            .err()
            .unwrap_or_else(|| panic!("{body:?} with {content_type} is not a judge response"));

        assert!(
            matches!(
                error,
                JudgeError::Fatal {
                    reason: FatalReason::UndecodableBody
                }
            ),
            "{body:?} with {content_type}: {error:?}"
        );
        assert!(delays.take().is_empty(), "{body:?} is not retried");
        assert_eq!(server.requests().len(), 1, "{body:?} is not retried");
    }
}

#[test]
fn a_204_is_not_a_judge_response() {
    let server = MockServer::start();
    server.push(Step::respond(204, ""));
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE).expect("transport");

    let error = transport
        .request(&payload())
        .expect_err("no body, no response");

    assert!(matches!(
        error,
        JudgeError::Fatal {
            reason: FatalReason::UndecodableBody
        }
    ));
}

#[test]
fn a_redirect_is_followed_within_the_attempt() {
    // 307 keeps the method and the body; 302 drops them, as the reference session does.
    let server = MockServer::start();
    server.push(
        Step::respond(307, "").with_header("Location", format!("{}/decisions", server.url())),
    );
    server.push(Step::respond(302, "").with_header("Location", "/elsewhere"));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE).expect("transport");

    let response = transport
        .request(&payload())
        .expect("the last target answers");

    assert_eq!(response.model, "jev-1");
    assert_eq!(
        response.http_attempts,
        Some(1),
        "a redirect is not an attempt"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        (requests[0].method.as_str(), requests[0].target.as_str()),
        ("POST", "/systemone")
    );
    assert_eq!(
        (requests[1].method.as_str(), requests[1].target.as_str()),
        ("POST", "/decisions")
    );
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer t9-secret-key")
    );
    assert_eq!(requests[1].body, payload().to_bytes());
    assert_eq!(
        (requests[2].method.as_str(), requests[2].target.as_str()),
        ("GET", "/elsewhere")
    );
    assert!(requests[2].body.is_empty());
}

#[test]
fn a_redirect_loop_ends_the_request_for_good() {
    let server = MockServer::start();
    for _ in 0..10 {
        server.push(Step::respond(302, "").with_header("Location", "/loop"));
    }
    let delays = Delays::default();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("transport")
        .with_sleeper(delays.sleeper());

    let error = transport.request(&payload()).expect_err("no answer");

    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::Status { status: 302 }
            }
        ),
        "{error:?}"
    );
    assert!(delays.take().is_empty(), "not retried");
    assert_eq!(
        server.requests().len(),
        10,
        "the request and nine redirects"
    );
}

#[test]
fn requests_from_several_threads_run_at_once_on_one_runtime() {
    // The reference scores its batches at the same time on one session; the
    // transport is `Sync`, so its one runtime serves every caller at once.
    let callers: u32 = 4;
    let timeout = Duration::from_secs(1);
    let server = MockServer::start();
    for _ in 0..callers {
        server.push(Step::Hold);
    }
    for _ in 0..callers {
        server.push(Step::respond(200, JUDGE_RESPONSE));
    }
    let delays = Delays::default();
    let transport = Arc::new(
        HttpTransport::new(&server.url(), KEY, timeout)
            .expect("transport")
            .with_sleeper(delays.sleeper()),
    );

    let started = Instant::now();
    let (finished, outcomes) = mpsc::channel();
    for _ in 0..callers {
        let (finished, transport) = (finished.clone(), Arc::clone(&transport));
        thread::spawn(move || {
            let _ = finished.send(transport.request(&payload()));
        });
    }
    drop(finished);
    for _ in 0..callers {
        let response = outcomes
            .recv_timeout(PATIENCE)
            .expect("every request returns")
            .expect("the second attempt answers");
        assert_eq!(response.http_attempts, Some(2));
        assert_eq!(
            counts(&response.failed_attempts),
            [("timeout".to_owned(), 1)]
        );
    }

    assert_eq!(server.requests().len(), 2 * callers as usize);
    assert_eq!(delays.take(), secs(&[1; 4]));
    // One after the other, the first attempts alone would take four times
    // the timeout.
    assert!(
        started.elapsed() < timeout * callers,
        "the requests did not overlap: {:?}",
        started.elapsed()
    );
}
