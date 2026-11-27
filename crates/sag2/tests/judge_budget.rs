#![cfg(feature = "tiktoken")]

//! The judge's token budgets at their boundaries.  The reference pins them in
//! `test_sag2.py:458-489` with a stub token counter; here the counter is the
//! real `o200k_base` encoder.  The numbers are written out instead of read
//! from the product: they are the reference's budgets (`sag2.py:868-876`), so
//! a drift of the product's constants fails these tests.

use std::collections::BTreeSet;
use std::sync::Mutex;

use sag2::{
    Answer, BatchedJudge, Candidate, Hit, Judge, JudgeError, Object, Payload, Response, RoundUsage,
    Transport, Value,
};

/// One `o200k_base` token per repeat inside a `candidate_passage`; the
/// 64000-token round below relies on that and checks it.
const UNIT: &str = "token ";

/// Doublings the search for the first refused count may make before it fails.
/// The real encoder refuses near 32000 repeats (one token per unit, which the
/// second test checks), so the search doubles 15 times to reach 32768; 20
/// leaves five spare for another tokens-per-repeat rate, and stops a missing
/// refusal at 2^20 repeats (about a million tokens) instead of hanging.
const MAX_DOUBLINGS: u32 = 20;

/// Answers every question with a valid score and keeps each payload it was
/// given.
#[derive(Default)]
struct Recorder {
    payloads: Mutex<Vec<Payload>>,
}

impl Recorder {
    /// Removes and returns the payloads received so far, in request order.
    fn take(&self) -> Vec<Payload> {
        std::mem::take(&mut *self.payloads.lock().expect("payload log"))
    }
}

impl Transport for Recorder {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        self.payloads
            .lock()
            .expect("payload log")
            .push(payload.clone());
        let answers = payload
            .questions
            .iter()
            .map(|(key, _)| {
                (
                    key.clone(),
                    Answer {
                        question_type: "noul".to_owned(),
                        noul: 0.5,
                    },
                )
            })
            .collect();
        Ok(Response {
            model: "recorder".to_owned(),
            answers,
            input_tokens: 1,
            output_tokens: 1,
            request_attempts: 1,
            http_attempts: None,
            failed_attempts: Object::new(),
        })
    }
}

fn candidate(id: i64, content: &str) -> Candidate {
    Candidate {
        hit: Hit {
            id,
            document_id: id,
            title: "Large".to_owned(),
            heading: String::new(),
            content: content.to_owned(),
            full_doc: None,
            spans: Vec::new(),
            characters: 0,
            source_id: String::new(),
            score: 0.0,
        },
        hop: 0,
        fusion_score: 0.0,
        jev_score: 0.0,
        jev_model: None,
        previous_jev_score: None,
    }
}

/// `count` candidates of `units` units each, the last one `extra` units
/// longer.
fn candidates(count: i64, units: usize, extra: usize) -> Vec<Candidate> {
    let mut candidates: Vec<Candidate> = (0..count)
        .map(|id| candidate(id, &UNIT.repeat(units)))
        .collect();
    let last = candidates.last_mut().expect("at least one candidate");
    last.hit.content.push_str(&UNIT.repeat(extra));
    candidates
}

/// Scores one candidate of `repeats` units and returns the round's result
/// with the payloads the transport received for it.
fn score_one(
    judge: &BatchedJudge<Recorder>,
    repeats: usize,
) -> (Result<RoundUsage, JudgeError>, Vec<Payload>) {
    let result = judge
        .score("Anchor", &[candidate(1, &UNIT.repeat(repeats))], &[], None)
        .map(|(_, usage)| usage);
    (result, judge.transport().take())
}

/// `instructions.candidate_passage` of a built question value.
fn passage(question: &Value) -> &str {
    let Value::Object(object) = question else {
        panic!("a question is an object: {question:?}")
    };
    let Some(Value::Object(instructions)) = object.get("instructions") else {
        panic!("a question carries instructions: {question:?}")
    };
    let Some(Value::Str(passage)) = instructions.get("candidate_passage") else {
        panic!("the instructions carry the passage: {question:?}")
    };
    passage
}

#[test]
fn a_candidate_above_32000_tokens_is_refused_without_a_request() {
    let judge = BatchedJudge::new(Recorder::default());
    // The estimate grows with the repeat count, so the smallest refused count
    // lies between a count that fits and one that does not.
    let mut fits = 0;
    let mut refused = 1;
    let mut doublings = 0;
    while score_one(&judge, refused).0.is_ok() {
        doublings += 1;
        assert!(
            doublings <= MAX_DOUBLINGS,
            "a candidate of {refused} units is scored: the context-budget refusal is missing"
        );
        fits = refused;
        refused *= 2;
    }
    while refused - fits > 1 {
        let middle = fits + (refused - fits) / 2;
        if score_one(&judge, middle).0.is_ok() {
            fits = middle;
        } else {
            refused = middle;
        }
    }

    let (result, payloads) = score_one(&judge, refused);
    let Err(JudgeError::Contract { detail }) = result else {
        panic!("{refused} units are refused")
    };
    assert!(
        detail
            .contains("exceeds 32000-token context budget (32001); source text was not truncated"),
        "{detail}"
    );
    assert!(
        payloads.is_empty(),
        "a refused candidate sends no request, got {}",
        payloads.len()
    );

    let (result, payloads) = score_one(&judge, refused - 1);
    let usage = result.unwrap_or_else(|error| panic!("{} units fit, got {error:?}", refused - 1));
    assert_eq!(usage.requests, 1, "one candidate fits one request");
    assert_eq!(payloads.len(), 1);
}

#[test]
fn a_round_splits_only_above_64000_estimated_tokens() {
    // Sized so that the extension of the last candidate below keeps it under
    // the 32000-token context budget.
    const EQUAL: i64 = 8;
    const UNITS: usize = 5000;

    let judge = BatchedJudge::new(Recorder::default());
    let (_, usage) = judge
        .score("Anchor", &candidates(EQUAL, UNITS, 0), &[], None)
        .expect("the equal candidates fit one request");
    assert_eq!(usage.requests, 1);
    let missing = 64_000 - usage.batches[0].estimated_input_tokens;

    let judge = BatchedJudge::new(Recorder::default());
    let (_, usage) = judge
        .score("Anchor", &candidates(EQUAL, UNITS, missing), &[], None)
        .expect("a round estimated at exactly 64000 tokens is sent");
    assert_eq!(usage.requests, 1, "exactly 64000 stays one request");
    assert_eq!(
        usage.batches[0].estimated_input_tokens, 64_000,
        "one unit adds exactly one token"
    );
    assert_eq!(judge.transport().take().len(), 1);

    let judge = BatchedJudge::new(Recorder::default());
    let (_, usage) = judge
        .score("Anchor", &candidates(EQUAL, UNITS, missing + 1), &[], None)
        .expect("a round estimated at 64001 tokens is sent");
    let payloads = judge.transport().take();
    assert_eq!(usage.requests, 2, "one token more splits the round");
    assert_eq!(usage.batches.len(), 2);
    let estimates: Vec<usize> = usage
        .batches
        .iter()
        .map(|batch| batch.estimated_input_tokens)
        .collect();
    assert!(
        estimates.iter().all(|&estimate| estimate <= 64_000),
        "{estimates:?}"
    );
    let keys: Vec<&str> = payloads
        .iter()
        .flat_map(|payload| payload.questions.iter().map(|(key, _)| key.as_str()))
        .collect();
    let expected: Vec<String> = (0..EQUAL).map(|id| format!("candidate_{id}")).collect();
    assert_eq!(keys, expected, "the split keeps the candidate order");
}

#[test]
fn a_large_round_is_split_without_losing_a_candidate() {
    let candidates = candidates(100, 2500, 0);
    let judge = BatchedJudge::new(Recorder::default());
    let (scored, usage) = judge
        .score("Anchor", &candidates, &[], None)
        .expect("every candidate fits the context budget");
    let payloads = judge.transport().take();

    assert!(
        payloads.len() > 3,
        "a round of 100 large candidates needs more than three requests, got {}",
        payloads.len()
    );
    assert_eq!(usage.requests, payloads.len());
    let estimates: Vec<usize> = usage
        .batches
        .iter()
        .map(|batch| batch.estimated_input_tokens)
        .collect();
    assert!(
        estimates.iter().all(|&estimate| estimate <= 64_000),
        "{estimates:?}"
    );
    let states: BTreeSet<&str> = payloads
        .iter()
        .map(|payload| payload.state.as_str())
        .collect();
    assert_eq!(states.len(), 1, "every request carries the same state");

    let questions: Vec<(&str, &Value)> = payloads
        .iter()
        .flat_map(|payload| {
            payload
                .questions
                .iter()
                .map(|(key, value)| (key.as_str(), value))
        })
        .collect();
    let expected: Vec<String> = candidates
        .iter()
        .map(|candidate| format!("candidate_{}", candidate.hit.id))
        .collect();
    assert_eq!(
        questions.iter().map(|(key, _)| *key).collect::<Vec<_>>(),
        expected,
        "every candidate is sent exactly once, in order"
    );
    for ((key, value), candidate) in questions.iter().zip(&candidates) {
        assert_eq!(passage(value), candidate.hit.content, "{key} was truncated");
    }
    let ids: Vec<i64> = scored.iter().map(|candidate| candidate.hit.id).collect();
    assert_eq!(ids, (0..100).collect::<Vec<_>>());
}
