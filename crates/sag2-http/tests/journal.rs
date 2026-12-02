//! The journal: a record replayed, attempts and successes recorded, the
//! failure rule, the redaction and the accounting.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use common::{
    capture_logs, counts, logged_lines, payload, secs, Delays, MockServer, Scratch, Step,
    JUDGE_RESPONSE, KEY, PATIENCE,
};
use sag2::{FatalReason, JudgeError, Object, Payload, Transport, TransportKind, Value};
use sag2_http::{Cancel, HttpTransport, ReplayTransport, RequestJournal, TokenUsage};
use serde_json::{json, Value as Json};
use sha2::{Digest, Sha256};

/// The reference's digest of `["http://127.0.0.1:1/systemone", {"model": "m",
/// "state": "{}", "questions": {}}]`, from its own `compact_json`
/// (`T10-vector-reference-stdlib.log`).
const REFERENCE_DIGEST: &str = "9baea73f0af970605261ff51a3ab2b0de7b6804272d280ecef1f8e54ec57d213";

/// The endpoint of that vector.
const VECTOR: &str = "http://127.0.0.1:1/systemone";

/// `sha256` of `text` in lowercase hex, computed here.
fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A journal over `server` whose transport never sleeps.
fn journal(scratch: &Scratch, server: &MockServer, delays: &Delays) -> RequestJournal {
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("a transport")
        .with_sleeper(delays.sleeper());
    RequestJournal::new(scratch.path(), transport)
}

/// The endpoint `HttpTransport` posts to for `server`.
fn endpoint(server: &MockServer) -> String {
    format!("{}/systemone", server.url())
}

/// The digest of `payload` at `endpoint`, over the payload value `to_value`
/// builds.
fn digest_of(endpoint: &str, payload: &Payload) -> String {
    sha256(&sag2_json::compact_json(&Value::Array(vec![
        Value::Str(endpoint.to_owned()),
        payload.to_value(),
    ])))
}

/// `common::payload` under another model: another request.
fn modelled(model: &str) -> Payload {
    let mut payload = payload();
    payload.model = model.to_owned();
    payload
}

/// The files under `scratch/jev`, sorted by name.
fn files(scratch: &Scratch) -> Vec<String> {
    let mut names = fs::read_dir(scratch.path().join("jev"))
        .expect("the journal directory")
        .map(|entry| {
            entry
                .expect("a journal entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}

/// The text of the journal file `name`.
fn read(scratch: &Scratch, name: &str) -> String {
    fs::read_to_string(scratch.path().join("jev").join(name)).expect("a journal file")
}

/// The journal directory's path as the logged lines spell it.
fn directory(scratch: &Scratch) -> String {
    scratch.path().join("jev").display().to_string()
}

/// Whether a line holding `needle` was logged.
fn logged(needle: &str) -> bool {
    let lines = logged_lines();
    lines.iter().any(|line| line.contains(needle)) || {
        panic!("nothing logged with `{needle}`; the lines were {lines:?}")
    }
}

/// Writes a record the way the reference does (`model_api.py:83-91`): with
/// its `response` when `body` is a response body, without it when `None`.
fn write_record(
    scratch: &Scratch,
    endpoint: &str,
    payload: &Payload,
    body: Option<&str>,
) -> PathBuf {
    let path = scratch
        .path()
        .join("jev")
        .join(format!("{}.json", digest_of(endpoint, payload)));
    let mut record = json!({
        "endpoint": endpoint,
        "request": serde_json::from_str::<Json>(&sag2_json::compact_json(&payload.to_value()))
            .expect("the payload as JSON"),
        "raw_response": body.unwrap_or("saved before the body was validated"),
    });
    if let Some(body) = body {
        record["response"] = serde_json::from_str(body).expect("the saved body as JSON");
    }
    fs::create_dir_all(path.parent().expect("the journal directory"))
        .expect("the journal directory");
    fs::write(&path, serde_json::to_string_pretty(&record).expect("JSON")).expect("the record");
    path
}

#[test]
fn a_record_with_a_response_is_replayed_without_a_connection() {
    let scratch = Scratch::new("replay-hit");
    let server = MockServer::start();
    write_record(
        &scratch,
        &endpoint(&server),
        &payload(),
        Some(JUDGE_RESPONSE),
    );
    let transport = ReplayTransport::new(scratch.path(), &server.url());

    let response = transport.request(&payload()).expect("the record answers");

    assert_eq!(response.model, "jev-1");
    assert_eq!(response.answers.len(), 2);
    assert_eq!(response.answers[0].1.noul, 0.75);
    assert_eq!((response.input_tokens, response.output_tokens), (12, 34));
    assert_eq!(response.request_attempts, 1);
    assert_eq!(
        response.http_attempts, None,
        "the stored response has no such key"
    );
    assert!(counts(&response.failed_attempts).is_empty());
    assert!(
        server.requests().is_empty(),
        "the bound server was never contacted"
    );
    assert_eq!((transport.requests(), transport.hits()), (1, 1));
}

#[test]
fn a_record_whose_response_and_raw_response_disagree_is_refused() {
    let scratch = Scratch::new("replay-disagree");
    let server = MockServer::start();
    let path = write_record(
        &scratch,
        &endpoint(&server),
        &payload(),
        Some(JUDGE_RESPONSE),
    );
    // Hand-edit one field only, as a corrupted journal would: the saved
    // response and the raw body no longer say the same thing.
    let mut record: Json =
        serde_json::from_str(&fs::read_to_string(&path).expect("the record")).expect("JSON");
    record["raw_response"] = json!(r#"{"model":"jev-2","answers":{}}"#);
    fs::write(
        &path,
        serde_json::to_string_pretty(&record).expect("JSON"),
    )
    .expect("rewrite the record");

    let transport = ReplayTransport::new(scratch.path(), &server.url());
    let error = transport
        .request(&payload())
        .expect_err("the two fields disagree");

    let shown = path.display().to_string();
    assert!(
        matches!(
            &error,
            JudgeError::Fatal {
                reason: FatalReason::Journal { detail }
            } if detail.contains(&shown)
        ),
        "{error:?}"
    );
    assert_eq!((transport.requests(), transport.hits()), (1, 0));
    assert!(
        server.requests().is_empty(),
        "a record that exists is not sent again"
    );
}

#[test]
fn a_stored_response_keeps_the_counts_the_reference_reads_back() {
    let scratch = Scratch::new("replay-counts");
    let server = MockServer::start();
    let body =
        r#"{"model":"jev-1","answers":{},"http_attempts":3,"failed_attempts":{"http_503":2}}"#;
    write_record(&scratch, &endpoint(&server), &payload(), Some(body));
    let transport = ReplayTransport::new(scratch.path(), &server.url());

    let response = transport.request(&payload()).expect("the record answers");

    assert_eq!(response.http_attempts, Some(3));
    assert_eq!(
        counts(&response.failed_attempts),
        [("http_503".to_owned(), 2)]
    );
}

#[test]
fn a_missing_record_is_a_data_gap_under_the_reference_digest() {
    let scratch = Scratch::new("replay-miss");
    let transport = ReplayTransport::new(scratch.path(), VECTOR);
    let vector = Payload {
        model: "m".to_owned(),
        state: "{}".to_owned(),
        questions: Vec::new(),
    };

    let error = transport
        .request(&vector)
        .expect_err("nothing was recorded");

    let JudgeError::DataGap { digest } = &error else {
        panic!("{error:?}")
    };
    assert_eq!(digest, REFERENCE_DIGEST);
    // Computed here, over the key written out by hand.
    let mut object = Object::new();
    object.insert("model", Value::Str("m".to_owned()));
    object.insert("state", Value::Str("{}".to_owned()));
    object.insert("questions", Value::Object(Object::new()));
    let keyed = sag2_json::compact_json(&Value::Array(vec![
        Value::Str(VECTOR.to_owned()),
        Value::Object(object),
    ]));
    assert_eq!(
        keyed,
        r#"["http://127.0.0.1:1/systemone",{"model":"m","state":"{}","questions":{}}]"#
    );
    assert_eq!(digest.as_str(), sha256(&keyed).as_str());
    assert_eq!((transport.requests(), transport.hits()), (1, 0));
    // A base URL, with or without its trailing slash, keys the same request
    // as the endpoint it is completed to.
    for same in [
        "http://127.0.0.1:1",
        "http://127.0.0.1:1/",
        "http://127.0.0.1:1/systemone/",
    ] {
        let error = ReplayTransport::new(scratch.path(), same)
            .request(&vector)
            .expect_err("nothing was recorded");
        assert!(
            matches!(&error, JudgeError::DataGap { digest } if digest == REFERENCE_DIGEST),
            "{same}: {error:?}"
        );
    }
}

#[test]
fn a_record_without_a_response_must_be_inspected_before_the_request_is_sent_again() {
    let scratch = Scratch::new("replay-inspect");
    let server = MockServer::start();
    let path = write_record(&scratch, &endpoint(&server), &payload(), None);
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let journal = journal(&scratch, &server, &Delays::default());

    let error = journal
        .request(&payload())
        .expect_err("the record has no response");

    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::Journal { ref detail }
            } if detail.ends_with(&path.display().to_string())
        ),
        "{error:?}"
    );
    assert!(
        server.requests().is_empty(),
        "a request whose record exists is not sent"
    );
    assert!(journal.records().is_empty());
    assert_eq!(
        files(&scratch),
        [path
            .file_name()
            .expect("a file name")
            .to_string_lossy()
            .into_owned()],
        "no attempt file for a request that was not sent"
    );
    let transport = ReplayTransport::new(scratch.path(), &server.url());
    let error = transport
        .request(&payload())
        .expect_err("inspect the saved response first");
    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::Journal { ref detail }
            } if detail.ends_with(&path.display().to_string())
        ),
        "{error:?}"
    );
    assert_eq!(
        (transport.requests(), transport.hits()),
        (1, 0),
        "a record that answers nothing is no hit"
    );
}

#[test]
fn a_request_is_recorded_and_the_identical_one_is_reused() {
    let scratch = Scratch::new("record");
    let server = MockServer::start();
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();
    let journal = journal(&scratch, &server, &delays);
    let endpoint = endpoint(&server);
    let digest = digest_of(&endpoint, &payload());
    let attempt_file = format!("{digest}.attempt-0001.json");
    let record_file = format!("{digest}.json");

    let first = journal.request(&payload()).expect("the mock answers");

    assert_eq!(first.http_attempts, Some(1));
    assert_eq!(
        files(&scratch),
        [attempt_file.as_str(), record_file.as_str()]
    );
    let attempt = read(&scratch, &attempt_file);
    assert!(
        attempt.starts_with("{\n  \"status\": 200,\n  \"error\": null,\n  \"seconds\": "),
        "{attempt}"
    );
    assert!(
        attempt.contains("\n  \"body\": \"{\\\"model\\\":\\\"jev-1\\\""),
        "{attempt}"
    );
    assert!(attempt.ends_with("\"\n}\n"), "{attempt}");
    let parsed: Json = serde_json::from_str(&attempt).expect("JSON");
    assert_eq!(
        (
            parsed["status"].clone(),
            parsed["error"].clone(),
            parsed["body"].clone()
        ),
        (json!(200), Json::Null, json!(JUDGE_RESPONSE))
    );
    assert!(
        parsed["seconds"]
            .as_f64()
            .is_some_and(|seconds| seconds >= 0.0),
        "{parsed}"
    );
    let record = read(&scratch, &record_file);
    let head = format!(
        r#"{{
  "endpoint": "{endpoint}",
  "request": {{
    "model": "jev-1",
    "state": "{{\"query\":\"anchor birthplace depicts\"}}",
    "questions": {{
      "candidate_7": {{}},
      "candidate_9": {{}}
    }}
  }},
  "raw_response": "{{\"model\":\"jev-1\","#
    );
    assert!(record.starts_with(&head), "{record}");
    assert!(
        record.contains("\n  \"response\": {\n    \"answers\": {"),
        "{record}"
    );
    assert!(record.ends_with("}\n"), "{record}");
    let parsed: Json = serde_json::from_str(&record).expect("JSON");
    assert_eq!(parsed["endpoint"], json!(endpoint));
    assert_eq!(
        parsed["request"],
        serde_json::from_str::<Json>(&sag2_json::compact_json(&payload().to_value()))
            .expect("the payload as JSON")
    );
    assert_eq!(parsed["raw_response"], json!(JUDGE_RESPONSE));
    assert_eq!(
        parsed["response"],
        serde_json::from_str::<Json>(JUDGE_RESPONSE).expect("the body as JSON")
    );

    let second = journal.request(&payload()).expect("the record answers now");

    assert_eq!(second.model, "jev-1");
    assert_eq!(
        second.http_attempts, None,
        "a replay carries no attempt count of its own"
    );
    assert_eq!(
        server.requests().len(),
        1,
        "the identical request was not sent again"
    );
    assert_eq!(
        files(&scratch),
        [attempt_file.as_str(), record_file.as_str()]
    );
    let records = journal.records();
    assert_eq!(records.len(), 2);
    assert!(!records[0].reused);
    assert!(records[1].reused);
    assert_eq!(
        records
            .iter()
            .map(|record| record.payload_sha256.as_str())
            .collect::<Vec<_>>(),
        [digest.as_str(), digest.as_str()]
    );
    assert_eq!(
        records[0].usage,
        TokenUsage {
            input_tokens: 12,
            cached_input_tokens: 0,
            cache_write_input_tokens: 0,
            output_tokens: 34,
            reasoning_output_tokens: 0
        }
    );
    assert_eq!(
        (
            records[0].service.as_str(),
            records[0].provider_cost_usd,
            records[0].actual_model.as_deref()
        ),
        ("jev", None, Some("jev-1"))
    );
    let summary = journal.summary("jev");
    assert_eq!((summary.requests, summary.reused_requests), (2, 1));
    assert_eq!((summary.input_tokens, summary.output_tokens), (24, 68));
    assert_eq!(summary.provider_cost_usd, None);
    assert_eq!(summary.actual_models, ["jev-1"]);
    assert!(delays.take().is_empty());
}

#[test]
fn a_500_is_retried_three_times_and_the_failure_names_the_attempt_directory() {
    capture_logs();
    let scratch = Scratch::new("500");
    let server = MockServer::start();
    for _ in 0..4 {
        server.push(Step::respond(500, "later"));
    }
    let delays = Delays::default();
    let journal = journal(&scratch, &server, &delays);

    let error = journal.request(&payload()).expect_err("four 500s");

    assert!(
        matches!(
            error,
            JudgeError::Retryable {
                status: 500,
                attempt: 4,
                ..
            }
        ),
        "{error:?}"
    );
    let digest = digest_of(&endpoint(&server), &payload());
    let mut expected = Vec::new();
    for number in 1..=4 {
        let name = format!("{digest}.attempt-{number:04}.json");
        let attempt: Json = serde_json::from_str(&read(&scratch, &name)).expect("JSON");
        assert_eq!(
            attempt,
            json!({"status": 500, "error": null, "seconds": attempt["seconds"].clone(), "body": "later"})
        );
        expected.push(name);
    }
    assert_eq!(files(&scratch), expected, "no record file");
    assert_eq!(delays.take(), secs(&[1, 2, 4]));
    assert!(
        logged(&format!(
            "jev request failed: HTTP 500, None; see {}",
            directory(&scratch)
        )),
        "{:?}",
        logged_lines()
    );
    assert!(journal.records().is_empty());
}

#[test]
fn a_400_ends_the_request_after_one_attempt() {
    capture_logs();
    let scratch = Scratch::new("400");
    let server = MockServer::start();
    server.push(Step::respond(400, "bad"));
    let delays = Delays::default();
    let journal = journal(&scratch, &server, &delays);

    let error = journal
        .request(&payload())
        .expect_err("a 400 is not retried");

    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::Status { status: 400 }
            }
        ),
        "{error:?}"
    );
    let digest = digest_of(&endpoint(&server), &payload());
    assert_eq!(files(&scratch), [format!("{digest}.attempt-0001.json")]);
    assert!(delays.take().is_empty());
    assert!(
        logged(&format!(
            "jev request failed: HTTP 400, None; see {}",
            directory(&scratch)
        )),
        "{:?}",
        logged_lines()
    );
}

#[test]
fn a_499_is_retried_without_spending_a_limited_retry() {
    let scratch = Scratch::new("499");
    let server = MockServer::start();
    server.push(Step::respond(499, ""));
    server.push(Step::respond(499, ""));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();
    let journal = journal(&scratch, &server, &delays);

    let response = journal
        .request(&payload())
        .expect("the third attempt answers");

    assert_eq!(response.http_attempts, Some(3));
    assert_eq!(
        counts(&response.failed_attempts),
        [("http_499".to_owned(), 2)]
    );
    let digest = digest_of(&endpoint(&server), &payload());
    assert_eq!(
        files(&scratch),
        [
            format!("{digest}.attempt-0001.json"),
            format!("{digest}.attempt-0002.json"),
            format!("{digest}.attempt-0003.json"),
            format!("{digest}.json"),
        ]
    );
    for number in [1, 2] {
        let attempt: Json = serde_json::from_str(&read(
            &scratch,
            &format!("{digest}.attempt-{number:04}.json"),
        ))
        .expect("JSON");
        assert_eq!(
            (
                attempt["status"].clone(),
                attempt["error"].clone(),
                attempt["body"].clone()
            ),
            (json!(499), Json::Null, json!(""))
        );
    }
    assert_eq!(delays.take(), secs(&[1, 2]));
}

#[test]
fn the_api_key_never_reaches_a_file() {
    let scratch = Scratch::new("redaction");
    let server = MockServer::start();
    let body =
        r#"{"model":"jev-1","answers":{},"echo":"issued for t9-secret-key and T9-SECRET-KEY"}"#;
    server.push(Step::respond(200, body));
    server.push(Step::respond(500, "denied for t9-secret-key"));
    server.push(Step::respond(400, "denied again for t9-secret-key"));
    let journal = journal(&scratch, &server, &Delays::default());
    journal
        .request(&payload())
        .expect("the body is a judge response");
    journal
        .request(&modelled("again"))
        .expect_err("the second request fails");

    let files = files(&scratch);
    // The second request's 500 is retried and its 400 ends it: two attempt
    // files of its own, beside the first request's.
    assert_eq!(files.len(), 4, "{files:?}");
    for name in &files {
        let text = read(&scratch, name);
        assert!(text.contains("<REDACTED>"), "{name} was not redacted");
        assert!(!text.contains(KEY), "{name} holds the key");
    }
    let record = files
        .iter()
        .find(|name| !name.contains(".attempt-"))
        .expect("the record file");
    let parsed: Json = serde_json::from_str(&read(&scratch, record)).expect("JSON");
    assert_eq!(
        parsed["raw_response"],
        json!(body.replace(KEY, "<REDACTED>"))
    );
    assert_eq!(
        parsed["response"]["echo"],
        json!("issued for <REDACTED> and T9-SECRET-KEY")
    );
}

#[test]
fn an_escaped_echo_of_the_key_is_redacted_in_the_decoded_response() {
    let scratch = Scratch::new("escaped-key");
    let server = MockServer::start();
    // `\u0074` is `t`: the byte-level redaction sees no `t9-secret-key`, but
    // parsing the body turns the escape back into the key.
    let body = r#"{"model":"jev-1","answers":{},"echo":"\u00749-secret-key"}"#;
    server.push(Step::respond(200, body));
    let journal = journal(&scratch, &server, &Delays::default());
    journal.request(&payload()).expect("a judge response");

    let record = files(&scratch)
        .into_iter()
        .find(|name| !name.contains(".attempt-"))
        .expect("the record file");
    let parsed: Json = serde_json::from_str(&read(&scratch, &record)).expect("JSON");
    assert_eq!(
        parsed["response"]["echo"],
        json!("<REDACTED>"),
        "the decoded echo holds the key: {parsed}"
    );
    assert!(
        parsed["raw_response"]
            .as_str()
            .is_some_and(|raw| raw.contains(r"\u00749-secret-key")),
        "the raw body still holds the escaped form: {parsed}"
    );
    for name in files(&scratch) {
        assert!(!read(&scratch, &name).contains(KEY), "{name} holds the key");
    }
}

#[test]
fn usage_and_cost_are_accounted_per_service() {
    let scratch = Scratch::new("usage");
    let server = MockServer::start();
    let second_names = r#"{"model":"jev-2","answers":{},"usage":{"prompt_tokens":11,"completion_tokens":22,"prompt_tokens_details":{"cached_tokens":3},"completion_tokens_details":{"reasoning_tokens":4},"cost":0.5}}"#;
    let bare = r#"{"model":"jev-1","answers":{}}"#;
    let first_names = r#"{"model":"jev-2","answers":{},"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":7,"cache_write_tokens":2},"output_tokens":5,"output_tokens_details":{"reasoning_tokens":1},"cost":0.25}}"#;
    for body in [second_names, bare, first_names, second_names] {
        server.push(Step::respond(200, body));
    }
    let journal = journal(&scratch, &server, &Delays::default());
    for model in ["a", "b", "c", "d"] {
        journal.request(&modelled(model)).expect("a 200");
    }

    let records = journal.records();
    assert_eq!(
        records
            .iter()
            .map(|record| record.usage)
            .collect::<Vec<_>>(),
        [
            TokenUsage {
                input_tokens: 11,
                cached_input_tokens: 3,
                cache_write_input_tokens: 0,
                output_tokens: 22,
                reasoning_output_tokens: 4
            },
            TokenUsage::default(),
            TokenUsage {
                input_tokens: 100,
                cached_input_tokens: 7,
                cache_write_input_tokens: 2,
                output_tokens: 5,
                reasoning_output_tokens: 1
            },
            TokenUsage {
                input_tokens: 11,
                cached_input_tokens: 3,
                cache_write_input_tokens: 0,
                output_tokens: 22,
                reasoning_output_tokens: 4
            },
        ]
    );
    assert_eq!(
        records
            .iter()
            .map(|record| record.provider_cost_usd)
            .collect::<Vec<_>>(),
        [Some(0.5), None, Some(0.25), Some(0.5)]
    );
    let summary = journal.summary("jev");
    assert_eq!((summary.requests, summary.reused_requests), (4, 0));
    assert_eq!(
        (
            summary.input_tokens,
            summary.cached_input_tokens,
            summary.cache_write_input_tokens,
            summary.output_tokens,
            summary.reasoning_output_tokens
        ),
        (122, 13, 2, 49, 9)
    );
    assert_eq!(
        summary.provider_cost_usd, None,
        "one record reports no cost"
    );
    assert_eq!(summary.actual_models, ["jev-1", "jev-2"]);
    let other = journal.summary("llm");
    assert_eq!(other.requests, 0);
    assert_eq!(other.provider_cost_usd, Some(0.0));
    assert!(other.actual_models.is_empty());
}

#[test]
fn the_cost_is_summed_when_every_record_reports_one() {
    let scratch = Scratch::new("cost");
    let server = MockServer::start();
    let half = r#"{"model":"jev-2","answers":{},"usage":{"input_tokens":1,"cost":0.5}}"#;
    let quarter = r#"{"model":"jev-1","answers":{},"usage":{"input_tokens":2,"cost":0.25}}"#;
    for body in [half, quarter, half] {
        server.push(Step::respond(200, body));
    }
    let journal = journal(&scratch, &server, &Delays::default());
    for model in ["a", "b", "c"] {
        journal.request(&modelled(model)).expect("a 200");
    }

    let summary = journal.summary("jev");

    assert_eq!(summary.requests, 3);
    assert_eq!(summary.provider_cost_usd, Some(1.25));
    assert_eq!(summary.actual_models, ["jev-1", "jev-2"]);
    assert_eq!(summary.input_tokens, 4);
}

#[test]
fn a_200_whose_body_has_an_error_key_is_an_invalid_successful_response() {
    capture_logs();
    let scratch = Scratch::new("invalid-success");
    let server = MockServer::start();
    let body = r#"{"model":"jev-1","answers":{},"error":"the key t9-secret-key is denied"}"#;
    server.push(Step::respond(200, body));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let journal = journal(&scratch, &server, &Delays::default());
    let endpoint = endpoint(&server);
    let digest = digest_of(&endpoint, &payload());
    let record_file = format!("{digest}.json");

    let error = journal
        .request(&payload())
        .expect_err("the body has an error key");

    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::UndecodableBody
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        files(&scratch),
        [
            format!("{digest}.attempt-0001.json").as_str(),
            record_file.as_str()
        ]
    );
    let record: Json = serde_json::from_str(&read(&scratch, &record_file)).expect("JSON");
    assert_eq!(
        record,
        json!({
            "endpoint": endpoint,
            "request": serde_json::from_str::<Json>(&sag2_json::compact_json(&payload().to_value()))
                .expect("the payload as JSON"),
            "raw_response": body.replace(KEY, "<REDACTED>"),
        }),
        "the record is left without a response"
    );
    assert!(
        journal.records().is_empty(),
        "no successful response is counted"
    );
    assert!(
        logged(&format!(
            "Provider returned an invalid successful response: {}{}{record_file}",
            directory(&scratch),
            std::path::MAIN_SEPARATOR
        )),
        "{:?}",
        logged_lines()
    );

    // The next request finds the record and refuses to send the request again.
    let again = journal
        .request(&payload())
        .expect_err("inspect the saved response first");

    assert!(
        matches!(
            again,
            JudgeError::Fatal {
                reason: FatalReason::Journal { ref detail }
            } if detail.ends_with(&record_file)
        ),
        "{again:?}"
    );
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_200_that_is_no_object_leaves_its_record_without_a_response() {
    capture_logs();
    let scratch = Scratch::new("no-object");
    let server = MockServer::start();
    server.push(Step::respond(200, "[]"));
    let journal = journal(&scratch, &server, &Delays::default());
    let digest = digest_of(&endpoint(&server), &payload());

    let error = journal
        .request(&payload())
        .expect_err("not a judge response");

    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::UndecodableBody
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        files(&scratch),
        [
            format!("{digest}.attempt-0001.json"),
            format!("{digest}.json")
        ]
    );
    let record: Json =
        serde_json::from_str(&read(&scratch, &format!("{digest}.json"))).expect("JSON");
    assert_eq!(
        record,
        json!({"endpoint": endpoint(&server), "request": serde_json::from_str::<Json>(&sag2_json::compact_json(&payload().to_value())).expect("the payload as JSON"), "raw_response": "[]"})
    );
    assert!(
        logged(&format!(
            "Provider returned an invalid successful response: {}{}{digest}.json",
            directory(&scratch),
            std::path::MAIN_SEPARATOR
        )),
        "{:?}",
        logged_lines()
    );
    assert!(
        !logged_lines()
            .iter()
            .any(|line| line.contains("jev request failed: HTTP 200, None")),
        "the reference raises its ValueError and never reaches its RuntimeError: {:?}",
        logged_lines()
    );
    assert!(journal.records().is_empty());
}

#[test]
fn a_200_whose_error_is_false_as_python_reads_it_is_a_response() {
    // `model_api.py:86` reads `data.get("error")` as Python holds it: an
    // absent key, null, false, 0, 0.0, "", {} and [] are all false.
    let false_bodies = [
        r#"{"model":"jev-1","answers":{}}"#,
        r#"{"model":"jev-1","answers":{},"error":null}"#,
        r#"{"model":"jev-1","answers":{},"error":false}"#,
        r#"{"model":"jev-1","answers":{},"error":0}"#,
        r#"{"model":"jev-1","answers":{},"error":0.0}"#,
        r#"{"model":"jev-1","answers":{},"error":""}"#,
        r#"{"model":"jev-1","answers":{},"error":{}}"#,
        r#"{"model":"jev-1","answers":{},"error":[]}"#,
    ];
    let true_bodies = [
        r#"{"model":"jev-1","answers":{},"error":"x"}"#,
        r#"{"model":"jev-1","answers":{},"error":1}"#,
        r#"{"model":"jev-1","answers":{},"error":[0]}"#,
        r#"{"model":"jev-1","answers":{},"error":{"a":0}}"#,
    ];
    let scratch = Scratch::new("error-truthiness");
    let server = MockServer::start();
    let journal = journal(&scratch, &server, &Delays::default());

    for (index, body) in false_bodies.into_iter().enumerate() {
        server.push(Step::respond(200, body));
        let payload = modelled(&format!("false-{index}"));
        let digest = digest_of(&endpoint(&server), &payload);

        let response = journal.request(&payload).expect("the body is a response");

        assert_eq!(response.model, "jev-1", "{body}");
        let record: Json =
            serde_json::from_str(&read(&scratch, &format!("{digest}.json"))).expect("JSON");
        assert_eq!(record["response"]["model"], json!("jev-1"), "{body}");
        let sent: Json = serde_json::from_str(body).expect("the body as JSON");
        let expected = &sent["error"];
        match expected.as_f64() {
            Some(error) => assert_eq!(record["response"]["error"].as_f64(), Some(error)),
            None => assert_eq!(record["response"]["error"], *expected, "{body}"),
        }
        let records = journal.records();
        assert_eq!(records.len(), 2 * index + 1, "{body}: one record");
        assert!(!records[2 * index].reused, "{body}");

        let replay = journal.request(&payload).expect("the record answers");

        assert_eq!(replay.model, "jev-1", "{body}");
        assert_eq!(
            server.requests().len(),
            index + 1,
            "{body}: the replay sent nothing"
        );
        let records = journal.records();
        assert_eq!(records.len(), 2 * index + 2, "{body}");
        assert!(records[2 * index + 1].reused, "{body}");
    }

    for (index, body) in true_bodies.into_iter().enumerate() {
        server.push(Step::respond(200, body));
        let payload = modelled(&format!("true-{index}"));
        let digest = digest_of(&endpoint(&server), &payload);

        let error = journal
            .request(&payload)
            .expect_err("an error Python holds true is the invalid successful response");

        assert!(
            matches!(
                error,
                JudgeError::Fatal {
                    reason: FatalReason::UndecodableBody
                }
            ),
            "{body}: {error:?}"
        );
        let record: Json =
            serde_json::from_str(&read(&scratch, &format!("{digest}.json"))).expect("JSON");
        assert!(record.get("response").is_none(), "{body}");
    }
}

#[test]
fn a_body_that_is_not_utf8_leaves_no_file_and_no_record() {
    capture_logs();
    let scratch = Scratch::new("not-utf8");
    let server = MockServer::start();
    let mut body = br#"{"model":"jev-1","answers":{},"note":""#.to_vec();
    body.push(0xFF);
    body.extend_from_slice(b"\"}");
    for status in [200, 200, 400] {
        server.push(Step::respond_bytes(status, body.clone()));
    }
    let journal = journal(&scratch, &server, &Delays::default());

    // `model_api.py:70`: `response.text()` fails before the status is
    // examined, so nothing is written for such an attempt, whatever the status.
    for _ in 0..2 {
        let error = journal
            .request(&payload())
            .expect_err("the body is not text");
        assert!(
            matches!(
                error,
                JudgeError::Fatal {
                    reason: FatalReason::UndecodableBody
                }
            ),
            "{error:?}"
        );
    }
    let error = journal
        .request(&modelled("400"))
        .expect_err("the body is not text");
    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::Status { status: 400 }
            }
        ),
        "{error:?}"
    );

    assert_eq!(
        server.requests().len(),
        3,
        "nothing was recorded, so every request was sent"
    );
    assert!(
        !scratch.path().join("jev").exists(),
        "no attempt file and no record were written"
    );
    assert!(journal.records().is_empty());
    assert!(
        !logged_lines()
            .iter()
            .any(|line| line.contains(&directory(&scratch))),
        "nothing is logged for it: {:?}",
        logged_lines()
    );
}

#[test]
fn a_2xx_other_than_200_is_no_success() {
    capture_logs();
    let scratch = Scratch::new("201");
    let server = MockServer::start();
    server.push(Step::respond(201, JUDGE_RESPONSE));
    let journal = journal(&scratch, &server, &Delays::default());
    let digest = digest_of(&endpoint(&server), &payload());

    let error = journal
        .request(&payload())
        .expect_err("only a 200 is the success");

    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::Status { status: 201 }
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        files(&scratch),
        [format!("{digest}.attempt-0001.json")],
        "no record"
    );
    assert!(
        logged(&format!(
            "jev request failed: HTTP 201, None; see {}",
            directory(&scratch)
        )),
        "{:?}",
        logged_lines()
    );
    assert!(journal.records().is_empty());
}

#[test]
fn an_attempt_the_cancel_cuts_short_leaves_no_file_and_no_record() {
    capture_logs();
    let scratch = Scratch::new("cancel");
    let server = Arc::new(MockServer::start());
    server.push(Step::Hold);
    let cancel = Cancel::new();
    let transport = HttpTransport::new(&server.url(), KEY, PATIENCE)
        .expect("a transport")
        .with_cancel(cancel.clone());
    let journal = RequestJournal::new(scratch.path(), transport);
    let cancelling = {
        let server = Arc::clone(&server);
        std::thread::spawn(move || {
            let deadline = Instant::now() + PATIENCE;
            while server.requests().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "the server never saw the request"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            cancel.cancel();
        })
    };

    let error = journal
        .request(&payload())
        .expect_err("cancelled in flight");

    cancelling.join().expect("the cancelling thread");
    assert!(matches!(error, JudgeError::Cancelled), "{error:?}");
    assert!(
        !scratch.path().join("jev").exists(),
        "no attempt file and no record were written"
    );
    assert!(journal.records().is_empty());
}

#[test]
fn a_200_cut_off_before_its_body_arrives_leaves_an_attempt_file_and_no_record() {
    capture_logs();
    let scratch = Scratch::new("cut-off");
    let server = MockServer::start();
    server.push(Step::truncate(200, JUDGE_RESPONSE, 10));
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let delays = Delays::default();
    let journal = journal(&scratch, &server, &delays);
    let digest = digest_of(&endpoint(&server), &payload());
    let attempt_file = format!("{digest}.attempt-0001.json");

    let error = journal
        .request(&payload())
        .expect_err("a cut-off body is no response");

    assert!(
        matches!(
            error,
            JudgeError::Transport {
                kind: TransportKind::Connection,
                attempt: 1
            }
        ),
        "{error:?}"
    );
    let attempt: Json = serde_json::from_str(&read(&scratch, &attempt_file)).expect("JSON");
    assert_eq!(
        attempt,
        json!({"status": 200, "error": "ClientConnectionError", "seconds": attempt["seconds"].clone(), "body": null})
    );
    assert!(delays.take().is_empty(), "a cut-off body is not delayed");

    // Nothing of the attempt but its file is kept, so the next request for the
    // digest is sent again.
    let after_first = files(&scratch);
    let second = journal.request(&payload());
    assert!(
        second.is_ok() && after_first == [attempt_file.as_str()],
        "the files after the cut-off attempt were {after_first:?}; the next request returned {second:?}"
    );
    let response = second.expect("sent again and answered intact");

    assert_eq!(response.http_attempts, Some(1));
    assert_eq!(server.requests().len(), 2);
    assert_eq!(
        files(&scratch),
        [
            attempt_file.as_str(),
            format!("{digest}.attempt-0002.json").as_str(),
            format!("{digest}.json").as_str(),
        ]
    );
    let records = journal.records();
    assert_eq!(records.len(), 1, "one record, accounted once");
    assert!(!records[0].reused);
    assert!(
        logged(&format!(
            "jev request failed: HTTP 200, ClientConnectionError; see {}",
            directory(&scratch)
        )),
        "{:?}",
        logged_lines()
    );
}

#[test]
fn attempt_files_are_numbered_after_the_ones_already_present() {
    let scratch = Scratch::new("numbering");
    let server = MockServer::start();
    let digest = digest_of(&endpoint(&server), &payload());
    let directory = scratch.path().join("jev");
    fs::create_dir_all(&directory).expect("the journal directory");
    for stale in 1..=2 {
        fs::write(
            directory.join(format!("{digest}.attempt-{stale:04}.json")),
            "{}",
        )
        .expect("a stale attempt file");
    }
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let journal = journal(&scratch, &server, &Delays::default());

    journal.request(&payload()).expect("a 200");

    assert_eq!(
        files(&scratch),
        [
            format!("{digest}.attempt-0001.json"),
            format!("{digest}.attempt-0002.json"),
            format!("{digest}.attempt-0003.json"),
            format!("{digest}.json"),
        ]
    );
    assert_eq!(
        read(&scratch, &format!("{digest}.attempt-0001.json")),
        "{}",
        "the stale files are not touched"
    );
}

#[test]
fn a_file_that_cannot_be_written_ends_the_request_at_once() {
    // A regular file where `jev` belongs: the failure is in the shape of the
    // directory, so it is the same under any user.
    let scratch = Scratch::new("unwritable");
    fs::write(
        scratch.path().join("jev"),
        "a file where the directory belongs",
    )
    .expect("the blocker");
    let server = MockServer::start();
    for _ in 0..4 {
        server.push(Step::respond(500, "later"));
    }
    let delays = Delays::default();
    let journal = journal(&scratch, &server, &delays);

    let error = journal
        .request(&payload())
        .expect_err("nothing could be written");

    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::Journal { .. }
            }
        ),
        "{error:?}"
    );
    // `model_api.py:16`: the reference's `mkdir` error names the directory.
    assert!(
        error
            .to_string()
            .contains(&format!("'{}'", directory(&scratch))),
        "{error}"
    );
    assert_eq!(server.requests().len(), 1, "no further request is sent");
    assert!(
        delays.take().is_empty(),
        "no backoff follows the failed write"
    );
    assert!(journal.records().is_empty());
}

#[test]
fn a_file_is_written_beside_its_target_and_renamed_into_place() {
    let scratch = Scratch::new("rename");
    let server = MockServer::start();
    let digest = digest_of(&endpoint(&server), &payload());
    // The directory counts as a present attempt file (`model_api.py:59`), so
    // the next one is numbered 2 and finds it in its way.
    let blocked = format!("{digest}.attempt-0002.json");
    fs::create_dir_all(scratch.path().join("jev").join(&blocked))
        .expect("a directory where the attempt file belongs: no rename can replace it");
    server.push(Step::respond(200, JUDGE_RESPONSE));
    let journal = journal(&scratch, &server, &Delays::default());

    let error = journal.request(&payload()).expect_err("the rename failed");

    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: FatalReason::Journal { ref detail }
            } if detail.contains(&blocked)
        ),
        "{error:?}"
    );
    let mut names = files(&scratch);
    names.retain(|name| name != &blocked);
    assert_eq!(
        names,
        [format!("{digest}.attempt-0002.tmp")],
        "the temporary file is where the reference leaves it"
    );
    let temporary = read(&scratch, &format!("{digest}.attempt-0002.tmp"));
    assert!(
        temporary.starts_with("{\n  \"status\": 200,\n  \"error\": null,\n  \"seconds\": "),
        "{temporary}"
    );
    assert!(
        scratch.path().join("jev").join(&blocked).is_dir(),
        "the target was not replaced"
    );
}
