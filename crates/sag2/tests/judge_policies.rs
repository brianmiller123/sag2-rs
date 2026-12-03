#![cfg(feature = "tiktoken")]

//! Opt-in judge policies: an oversized candidate can be skipped instead of
//! failing the round (SAG-Wiki `models.rs:372-377`).  The default stays the
//! reference's contract error, so the gate fixtures are untouched.

use std::sync::Mutex;

use sag2::{
    Answer, BatchedJudge, BisectTransport, Candidate, Hit, Judge, JudgeError, Object, Oversized,
    Payload, Response, RoundUsage, Transport,
};

/// Answers every question with `0.5` and keeps each payload it was given.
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
        Ok(Response {
            model: "recorder".to_owned(),
            answers: payload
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
                .collect(),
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
            title: "Title".to_owned(),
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

/// Comfortably above the 32000-token context budget.
fn oversized() -> String {
    "token ".repeat(40_000)
}

fn question_keys(payload: &Payload) -> Vec<&str> {
    payload
        .questions
        .iter()
        .map(|(key, _)| key.as_str())
        .collect()
}

#[test]
fn an_oversized_candidate_fails_the_round_by_default() {
    // The default accounting carries no skipped candidate, which is what the
    // Gate C-2 JSON builder reads: it names its fields and never sees this one.
    assert!(RoundUsage::default().skipped_ids.is_empty());

    let judge = BatchedJudge::new(Recorder::default());
    let candidates = [
        candidate(1, &oversized()),
        candidate(2, "small passage"),
        candidate(3, "another passage"),
    ];
    let error = judge
        .score("Anchor", &candidates, &[], None)
        .expect_err("the default policy refuses the round");
    assert!(
        matches!(error, JudgeError::Contract { ref detail } if detail.contains("exceeds 32000-token context budget")),
        "{error:?}"
    );
    assert!(
        judge.transport().take().is_empty(),
        "a refused round sends no request"
    );
}

#[test]
fn skip_scores_the_rest_and_reports_the_skipped_id() {
    let judge = BatchedJudge::new(Recorder::default()).with_oversized(Oversized::Skip);
    let candidates = [
        candidate(2, "small passage"),
        candidate(1, &oversized()),
        candidate(3, "another passage"),
    ];
    let (scored, usage) = judge
        .score("Anchor", &candidates, &[], None)
        .expect("the oversized candidate is left out");

    let ids: Vec<i64> = scored.iter().map(|candidate| candidate.hit.id).collect();
    assert_eq!(ids, [2, 3], "both normal candidates are scored in order");
    assert!(scored.iter().all(|candidate| candidate.jev_score == 0.5));
    assert_eq!(usage.skipped_ids, [1], "the skipped id is reported");
    assert_eq!(usage.judgments, 2, "only scored candidates are counted");
    assert_eq!(usage.requests, 1);

    let payloads = judge.transport().take();
    assert_eq!(payloads.len(), 1);
    assert_eq!(
        question_keys(&payloads[0]),
        ["candidate_2", "candidate_3"],
        "the skipped candidate is absent from the request"
    );
}

/// The rejection a [`Limited`] transport reports.
#[derive(Clone, Copy)]
enum Rejection {
    Status(u16),
    Contract(&'static str),
}

/// Rejects a payload above `max_questions` and answers the rest; records every
/// request's question count.
struct Limited {
    max_questions: usize,
    rejection: Rejection,
    calls: Mutex<Vec<usize>>,
}

impl Limited {
    fn new(max_questions: usize, rejection: Rejection) -> Self {
        Limited {
            max_questions,
            rejection,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<usize> {
        self.calls.lock().expect("call log").clone()
    }
}

impl Transport for Limited {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        self.calls
            .lock()
            .expect("call log")
            .push(payload.questions.len());
        if payload.questions.len() > self.max_questions {
            return Err(match self.rejection {
                Rejection::Status(status) => JudgeError::Fatal {
                    reason: sag2::FatalReason::Status { status },
                },
                Rejection::Contract(detail) => JudgeError::Contract {
                    detail: detail.to_owned(),
                },
            });
        }
        Ok(Response {
            model: "limited".to_owned(),
            answers: payload
                .questions
                .iter()
                .map(|(key, _)| {
                    (
                        key.clone(),
                        Answer {
                            question_type: "noul".to_owned(),
                            noul: 0.25,
                        },
                    )
                })
                .collect(),
            input_tokens: 1,
            output_tokens: 1,
            request_attempts: 1,
            http_attempts: None,
            failed_attempts: Object::new(),
        })
    }
}

fn scored_scores(candidates: &[Candidate]) -> Vec<(i64, f64)> {
    candidates
        .iter()
        .map(|candidate| (candidate.hit.id, candidate.jev_score))
        .collect()
}

fn normals(count: i64) -> Vec<Candidate> {
    (1..=count)
        .map(|id| candidate(id, "small passage"))
        .collect()
}

#[test]
fn a_rejected_batch_is_bisected_and_the_halves_merge() {
    let candidates = normals(4);
    let judge = BatchedJudge::new(BisectTransport::new(Limited::new(
        2,
        Rejection::Status(400),
    )));
    let (scored, usage) = judge
        .score("Anchor", &candidates, &[], None)
        .expect("the provider rejects four, both halves fit");

    assert_eq!(
        scored.iter().map(|c| c.hit.id).collect::<Vec<_>>(),
        [1, 2, 3, 4],
        "merged answers keep question order"
    );
    assert!(scored.iter().all(|candidate| candidate.jev_score == 0.25));
    assert_eq!(
        judge.transport().inner().calls(),
        [4, 2, 2],
        "the rejected batch and its two halves"
    );
    assert_eq!(usage.batches.len(), 1, "one logical batch");
    assert_eq!(usage.batches[0].candidate_count, 4);
    assert_eq!(usage.batches[0].request_attempts, 3);
    assert_eq!(usage.requests, 3, "attempts count the rejected send too");
    assert_eq!(usage.judgments, 4);

    let plain = BatchedJudge::new(Limited::new(usize::MAX, Rejection::Status(400)));
    let (plain_scored, plain_usage) = plain
        .score("Anchor", &candidates, &[], None)
        .expect("an unrejected batch");
    assert_eq!(
        scored_scores(&scored),
        scored_scores(&plain_scored),
        "bisecting changes neither the answers nor their order"
    );
    assert_eq!(plain_usage.requests, 1);
}

#[test]
fn every_rejected_send_is_counted_in_request_attempts() {
    let judge = BatchedJudge::new(BisectTransport::new(Limited::new(
        2,
        Rejection::Status(422),
    )));
    let (scored, usage) = judge
        .score("Anchor", &normals(8), &[], None)
        .expect("four halves of two fit");

    assert_eq!(
        scored.iter().map(|c| c.hit.id).collect::<Vec<_>>(),
        (1..=8).collect::<Vec<_>>()
    );
    assert_eq!(
        judge.transport().inner().calls(),
        [8, 4, 2, 2, 4, 2, 2],
        "each split is sent after its rejected parent"
    );
    assert_eq!(usage.requests, 7);
    assert_eq!(usage.batches[0].request_attempts, 7);
}

#[test]
fn a_single_question_rejection_does_not_loop() {
    let judge = BatchedJudge::new(BisectTransport::new(Limited::new(
        0,
        Rejection::Status(400),
    )));
    let error = judge
        .score("Anchor", &[candidate(1, "small passage")], &[], None)
        .expect_err("one question cannot be split");

    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: sag2::FatalReason::Status { status: 400 }
            }
        ),
        "{error:?}"
    );
    assert_eq!(judge.transport().inner().calls(), [1]);
}

#[test]
fn a_non_question_rejection_is_not_bisected() {
    let candidates = normals(4);
    let judge = BatchedJudge::new(BisectTransport::new(Limited::new(
        2,
        Rejection::Status(401),
    )));
    let error = judge
        .score("Anchor", &candidates, &[], None)
        .expect_err("401 is not a question-count rejection");
    assert!(
        matches!(
            error,
            JudgeError::Fatal {
                reason: sag2::FatalReason::Status { status: 401 }
            }
        ),
        "{error:?}"
    );
    assert_eq!(judge.transport().inner().calls(), [4]);

    let judge = BatchedJudge::new(BisectTransport::new(Limited::new(
        2,
        Rejection::Contract("the endpoint refused for another reason"),
    )));
    let error = judge
        .score("Anchor", &candidates, &[], None)
        .expect_err("the phrase does not name a question count");
    assert!(matches!(error, JudgeError::Contract { .. }), "{error:?}");
    assert_eq!(judge.transport().inner().calls(), [4]);
}

#[test]
fn a_phrased_question_rejection_is_bisected() {
    let judge = BatchedJudge::new(BisectTransport::new(Limited::new(
        2,
        Rejection::Contract("too many questions: at most 16 items"),
    )));
    let (scored, usage) = judge
        .score("Anchor", &normals(4), &[], None)
        .expect("the question-count phrase is recognised");

    assert_eq!(scored.len(), 4);
    assert_eq!(judge.transport().inner().calls(), [4, 2, 2]);
    assert_eq!(usage.requests, 3);
}
