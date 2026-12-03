#![cfg(feature = "tiktoken")]

//! Opt-in judge policies: an oversized candidate can be skipped instead of
//! failing the round (SAG-Wiki `models.rs:372-377`).  The default stays the
//! reference's contract error, so the gate fixtures are untouched.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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

/// A success for `payload` that answers every question with `0.5`.
fn answered(payload: &Payload, model: &str) -> Response {
    Response {
        model: model.to_owned(),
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
    }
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

/// How long a fixture rendezvous waits before giving up: long enough for the
/// window's threads to arrive, short enough that a sequential round fails the
/// test's assertion instead of blocking the suite.
const GATE_WAIT: Duration = Duration::from_secs(2);

/// A rendezvous for `parties` requests that gives up after [`GATE_WAIT`].
struct Gate {
    parties: usize,
    arrived: Mutex<usize>,
    reached: Condvar,
}

impl Gate {
    fn new(parties: usize) -> Self {
        Gate {
            parties,
            arrived: Mutex::new(0),
            reached: Condvar::new(),
        }
    }

    fn wait(&self) {
        let mut arrived = self.arrived.lock().expect("gate");
        *arrived += 1;
        self.reached.notify_all();
        let deadline = Instant::now() + GATE_WAIT;
        while *arrived < self.parties {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next, _) = self
                .reached
                .wait_timeout(arrived, deadline - now)
                .expect("gate");
            arrived = next;
        }
    }
}

/// Answers every question with `0.5`.  With a gate, each request waits until
/// the window's calls meet, so overlap is observed rather than sampled; the
/// wait is bounded, so a sequential round fails the overlap assertion instead
/// of blocking the suite.
struct Window {
    overlap: usize,
    gate: Option<Gate>,
    calls: AtomicUsize,
    active: AtomicUsize,
    max: AtomicUsize,
}

impl Window {
    /// `overlap > 0` makes the first `overlap` requests wait for each other.
    fn new(overlap: usize) -> Self {
        Window {
            overlap,
            gate: (overlap > 0).then(|| Gate::new(overlap)),
            calls: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            max: AtomicUsize::new(0),
        }
    }

    fn max_concurrent(&self) -> usize {
        self.max.load(Ordering::SeqCst)
    }
}

impl Transport for Window {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(active, Ordering::SeqCst);
        // Only the first window waits: a later batch may run alone.
        if call <= self.overlap {
            self.gate.as_ref().expect("built with overlap").wait();
        }
        std::thread::sleep(Duration::from_millis(10));
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(Response {
            model: "window".to_owned(),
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
            input_tokens: 10,
            output_tokens: 5,
            request_attempts: 1,
            http_attempts: None,
            failed_attempts: Object::new(),
        })
    }
}

/// `count` candidates this wide fill more than one 64000-token batch at two
/// per batch, and each alone still fits the 32000-token context budget.
fn wide(count: i64) -> Vec<Candidate> {
    let passage = "token ".repeat(30_000);
    (1..=count).map(|id| candidate(id, &passage)).collect()
}

fn wide_candidates() -> Vec<Candidate> {
    wide(3)
}

/// Answers every question with `0.5`, slowly: the round has to race it.
#[derive(Default)]
struct Slow {
    calls: AtomicUsize,
}

impl Slow {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Transport for Slow {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        Ok(Response {
            model: "slow".to_owned(),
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

/// Fails the first batch at once and answers every other one slowly, gating
/// the first window so its sibling batch is already in flight.
struct FailFirst {
    calls: AtomicUsize,
    gate: Gate,
}

impl FailFirst {
    fn new() -> Self {
        FailFirst {
            calls: AtomicUsize::new(0),
            gate: Gate::new(2),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Transport for FailFirst {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.gate.wait();
        if question_keys(payload).contains(&"candidate_1") {
            return Err(JudgeError::Contract {
                detail: "the first batch failed".to_owned(),
            });
        }
        std::thread::sleep(Duration::from_millis(200));
        Ok(answered(payload, "fail-first"))
    }
}

/// Fails both batches of the first window: the earlier one after a delay and
/// the later one at once, so completion order is the reverse of request order.
struct TwoFailures {
    calls: AtomicUsize,
    gate: Gate,
}

impl TwoFailures {
    fn new() -> Self {
        TwoFailures {
            calls: AtomicUsize::new(0),
            gate: Gate::new(2),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Transport for TwoFailures {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.gate.wait();
        if question_keys(payload).contains(&"candidate_1") {
            std::thread::sleep(Duration::from_millis(50));
            return Err(JudgeError::Contract {
                detail: "the earlier batch failed".to_owned(),
            });
        }
        Err(JudgeError::Fatal {
            reason: sag2::FatalReason::Status { status: 400 },
        })
    }
}

#[test]
fn concurrent_batches_overlap_and_merge_in_request_order() {
    let candidates = wide_candidates();
    let sequential = BatchedJudge::new(Window::new(0));
    let (sequential_scored, sequential_usage) = sequential
        .score("Anchor", &candidates, &[], None)
        .expect("the sequential round");
    assert!(
        sequential_usage.batches.len() > 1,
        "the fixture must need more than one batch: {}",
        sequential_usage.batches.len()
    );

    let concurrent = BatchedJudge::new(Window::new(2)).with_concurrency(2);
    let (concurrent_scored, concurrent_usage) = concurrent
        .score("Anchor", &candidates, &[], None)
        .expect("the concurrent round");

    let observed = concurrent.transport().max_concurrent();
    assert!(
        observed > 1,
        "both batches were in flight at once: {observed}"
    );
    assert!(observed <= 2, "the window is bounded by two: {observed}");
    assert_eq!(
        concurrent_usage, sequential_usage,
        "answers and accounting keep the sequential batch order"
    );
    assert_eq!(
        scored_scores(&concurrent_scored),
        scored_scores(&sequential_scored)
    );
}

#[test]
fn a_deadline_stops_starting_batches_and_reports_itself() {
    let judge = BatchedJudge::new(Slow::default()).with_deadline(Duration::from_millis(50));
    let started = Instant::now();
    let error = judge
        .score("Anchor", &wide_candidates(), &[], None)
        .expect_err("the remaining batch may not start");

    assert!(
        matches!(error, JudgeError::Deadline { limit } if limit == Duration::from_millis(50)),
        "{error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the deadline did not hang: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_failed_batch_stops_the_window_from_claiming_more() {
    let judge = BatchedJudge::new(FailFirst::new()).with_concurrency(2);
    let error = judge
        .score("Anchor", &wide(7), &[], None)
        .expect_err("the first batch fails");

    assert!(
        matches!(
            error,
            JudgeError::Contract { ref detail } if detail == "the first batch failed"
        ),
        "the first batch's error is the round's: {error:?}"
    );
    assert_eq!(
        judge.transport().calls(),
        2,
        "the batch in flight with the failure was sent; the batches after it were not"
    );
}

#[test]
fn two_concurrent_failures_report_the_earliest_batch() {
    let judge = BatchedJudge::new(TwoFailures::new()).with_concurrency(2);
    let error = judge
        .score("Anchor", &wide(5), &[], None)
        .expect_err("both window batches fail");

    assert!(
        matches!(
            error,
            JudgeError::Contract { ref detail } if detail == "the earlier batch failed"
        ),
        "the earlier batch's error wins although the later one finished first: {error:?}"
    );
    assert_eq!(
        judge.transport().calls(),
        2,
        "both window batches were sent"
    );
}

#[test]
fn a_spent_deadline_with_concurrency_starts_no_batch() {
    let judge = BatchedJudge::new(Slow::default())
        .with_concurrency(2)
        .with_deadline(Duration::ZERO);
    let started = Instant::now();
    let error = judge
        .score("Anchor", &wide(7), &[], None)
        .expect_err("a zero deadline has already passed");

    assert!(
        matches!(error, JudgeError::Deadline { limit } if limit.is_zero()),
        "{error:?}"
    );
    assert_eq!(
        judge.transport().calls(),
        0,
        "no batch starts once the deadline has passed"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the deadline did not hang: {:?}",
        started.elapsed()
    );
}

thread_local! {
    /// The round [`Gated`] opened on this thread, latched by its handle.
    static OPEN_ROUND: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// Opens a round on the calling thread and answers only once its handle
/// latches it, so a test can tell whether a worker listens to the round.
#[derive(Default)]
struct Gated {
    opened: Arc<AtomicUsize>,
}

impl Gated {
    fn opened(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }
}

impl Transport for Gated {
    fn request(&self, _payload: &Payload) -> Result<Response, JudgeError> {
        let flag = OPEN_ROUND
            .with(|open| open.borrow().clone())
            .expect("a round is open on this thread");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !flag.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                return Err(JudgeError::Contract {
                    detail: "the round was never cancelled".to_owned(),
                });
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err(JudgeError::Cancelled)
    }

    fn canceller(&self) -> Option<sag2::Canceller> {
        let flag = Arc::new(AtomicBool::new(false));
        OPEN_ROUND.with(|open| *open.borrow_mut() = Some(Arc::clone(&flag)));
        self.opened.fetch_add(1, Ordering::SeqCst);
        Some(Arc::new(move || flag.store(true, Ordering::SeqCst)))
    }

    fn end_round(&self) {
        OPEN_ROUND.with(|open| {
            open.borrow_mut().take();
        });
    }
}

#[test]
fn a_round_cancel_reaches_every_concurrent_worker() {
    let opened = Arc::new(AtomicUsize::new(0));
    let judge = BatchedJudge::new(Gated {
        opened: Arc::clone(&opened),
    })
    .with_concurrency(2);
    let handle = judge.canceller().expect("a concurrent round handle");

    // The round runs on this thread; another thread latches it once the round
    // and both workers have opened their own transport rounds.
    let stopper = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        while opened.load(Ordering::SeqCst) < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        handle();
    });
    let result = judge.score("Anchor", &wide_candidates(), &[], None);
    judge.end_round();
    stopper.join().expect("the cancelling thread");

    assert!(
        matches!(result, Err(JudgeError::Cancelled)),
        "both in-flight workers are cancelled: {result:?}"
    );
    assert_eq!(
        judge.transport().opened(),
        3,
        "the round itself and both workers opened a transport round"
    );
}
