#![cfg(feature = "tiktoken")]

//! Opt-in judge policies: an oversized candidate can be skipped instead of
//! failing the round (SAG-Wiki `models.rs:372-377`).  The default stays the
//! reference's contract error, so the gate fixtures are untouched.

use std::sync::Mutex;

use sag2::{
    Answer, BatchedJudge, Candidate, Hit, Judge, JudgeError, Object, Oversized, Payload, Response,
    RoundUsage, Transport,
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
