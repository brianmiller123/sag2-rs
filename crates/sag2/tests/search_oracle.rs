#![cfg(feature = "tiktoken")]

//! Search-level behaviour the goldens cannot reach: `max_hops = 0` still calls
//! the judge (design §8.4), the multi-turn context branches of the payload
//! builder (`sag2.py:831-846`), which no fixture exercises, and a non-default
//! [`sag2::QueryMode`] reaching the retrieval expression.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sag2::{
    search, Answer, BatchedJudge, CancelToken, Candidate, CorpusIndex, FatalReason, FinalRanking,
    Hit, Judge, JudgeError, OracleJudge, Oversized, Payload, QueryMode, Response, RoundUsage,
    SearchContext, SearchError, SearchOptions, TraceEntry, Transport, TransportKind,
};
use sag2_index::{ChunkProfile, Document, IndexOptions, Profile, RebuildPolicy};
use sag2_json::Value;

fn corpus() -> [Document<'static>; 6] {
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
        // A whitespace-free Han document: the only shape whose `Phrase3`
        // expression differs from `Lexical` (`phrase_terms` splits on
        // whitespace first, so an English query's "phrases" dedupe against
        // its own unigrams).
        Document {
            title: "Han",
            text: "北京大学位于北京市海淀区。",
            path: None,
            idx: sag2::DocumentIdx::Absent,
        },
    ]
}

/// The build options every fixture index in this file uses.
fn index_options() -> IndexOptions {
    IndexOptions {
        chunk_chars: 2200,
        index_workers: 1,
        source_dir: None,
        profile: Profile::Sag2ZhV1,
        chunk_profile: ChunkProfile::default(),
        dictionary_dir: None,
        incremental: false,
        rebuild: RebuildPolicy::Always,
        force: false,
    }
}

fn open_index(directory: &Path) -> CorpusIndex {
    let documents = corpus();
    let (index, _) = CorpusIndex::open(
        &directory.join("search.sqlite"),
        &documents,
        "fixture",
        index_options(),
    )
    .expect("build the fixture index");
    index
}

fn candidate(id: i64, title: &str, content: &str) -> Candidate {
    Candidate {
        hit: Hit {
            id,
            document_id: id,
            title: title.to_owned(),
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

#[test]
fn the_default_ranking_still_applies_dpp() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let judge = BatchedJudge::new(OracleJudge::new());
    let relevance = search(
        &index,
        &judge,
        "Anchor",
        &SearchOptions {
            final_ranking: FinalRanking::Relevance,
            ..SearchOptions::default()
        },
    )
    .expect("search");
    let mut expected = relevance.candidates.clone();
    sag2::rank_dpp(&mut expected, &index.statistics().diversity_idf).expect("dpp");

    let default = search(&index, &judge, "Anchor", &SearchOptions::default()).expect("search");
    let ids = |candidates: &[Candidate]| -> Vec<i64> {
        candidates.iter().map(|item| item.hit.id).collect()
    };
    assert_eq!(
        ids(&default.candidates),
        ids(&expected),
        "the default result is still DPP(relevance order)"
    );
}

#[test]
fn relevance_ranking_is_the_judge_order_and_stable() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let judge = BatchedJudge::new(OracleJudge::new());
    let options = SearchOptions {
        final_ranking: FinalRanking::Relevance,
        ..SearchOptions::default()
    };
    let first = search(&index, &judge, "Anchor", &options).expect("search");
    let second = search(&index, &judge, "Anchor", &options).expect("search");

    let judged: Vec<i64> = first
        .trace
        .iter()
        .rev()
        .find_map(|entry| match entry {
            TraceEntry::Judge(trace) => Some(trace.scores.iter().map(|score| score.id).collect()),
            TraceEntry::Retrieval(_) => None,
        })
        .expect("the loop ends with a judge round");
    let ids: Vec<i64> = first.candidates.iter().map(|item| item.hit.id).collect();
    assert_eq!(
        ids,
        judged[..ids.len()],
        "Relevance is `ranked(retained)[:candidate_k]`, untouched"
    );
    let again: Vec<i64> = second.candidates.iter().map(|item| item.hit.id).collect();
    assert_eq!(ids, again, "the relevance order is stable across runs");
}

#[test]
fn max_hops_zero_still_scores_one_round() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let judge = BatchedJudge::new(OracleJudge::new());
    let result = search(
        &index,
        &judge,
        "Anchor",
        &SearchOptions {
            candidate_k: 3,
            seed_k: 1,
            max_hops: 0,
            expansion_term_limit: 2,
            context: None,
            query_mode: sag2::QueryMode::Lexical,
            scope: None,
            final_ranking: FinalRanking::Dpp,
            cancel: None,
        },
    )
    .expect("search");
    assert_eq!(result.algorithm, "SAG2");
    let stages: Vec<&str> = result
        .trace
        .iter()
        .map(|entry| match entry {
            sag2::TraceEntry::Retrieval(trace) => trace.stage,
            sag2::TraceEntry::Judge(_) => "jev",
        })
        .collect();
    assert_eq!(stages, ["bm25", "jev"]);
    assert!(!result.candidates.is_empty());
    assert!(result
        .candidates
        .iter()
        .all(|candidate| candidate.jev_model.as_deref() == Some("oracle-jev")));
    assert_eq!(result.usage.requests, 1);
    assert_eq!(
        result.usage.judgments,
        result.usage.batches[0].detail.candidate_count
    );
    assert!(
        result.usage.skipped_ids.is_empty(),
        "the default Oversized::Error policy omits nothing"
    );
}

/// `Usage` is the only place a `search()` caller sees an omitted candidate: a
/// skipped chunk never reaches `candidates` or the judge trace.
#[test]
fn a_skipped_candidate_reaches_the_search_usage() {
    let directory = tempfile::tempdir().expect("temp dir");
    // One passage far above the 32000-token context budget.  At this target the
    // whole document is a single chunk, so the one retrieved candidate is the
    // oversized one.
    let text = "needle ".repeat(40_000);
    let documents = [Document {
        title: "Oversized",
        text: &text,
        path: None,
        idx: sag2::DocumentIdx::Absent,
    }];
    let (index, _) = CorpusIndex::open(
        &directory.path().join("skipped.sqlite"),
        &documents,
        "skip-fixture",
        IndexOptions {
            chunk_chars: 300_000,
            ..index_options()
        },
    )
    .expect("build the oversized fixture");

    let judge = BatchedJudge::new(OracleJudge::new()).with_oversized(Oversized::Skip);
    let result = search(
        &index,
        &judge,
        "needle",
        &SearchOptions {
            max_hops: 0,
            ..SearchOptions::default()
        },
    )
    .expect("the oversized candidate is skipped instead of failing");

    assert_eq!(
        result.usage.skipped_ids.len(),
        1,
        "the omitted candidate is reported on the aggregate"
    );
    assert!(result.candidates.is_empty(), "nothing was scored");
}

#[test]
fn more_than_two_hops_is_refused() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let judge = BatchedJudge::new(OracleJudge::new());
    let error = search(
        &index,
        &judge,
        "Anchor",
        &SearchOptions {
            max_hops: 3,
            ..SearchOptions::default()
        },
    )
    .expect_err("three hops are not supported");
    assert!(error.to_string().contains("at most two expansion rounds"));
}

/// A transport that records payload bytes and answers every candidate.
struct Capture {
    payloads: Mutex<Vec<Vec<u8>>>,
    state: Mutex<Vec<String>>,
}

impl Capture {
    fn new() -> Self {
        Capture {
            payloads: Mutex::new(Vec::new()),
            state: Mutex::new(Vec::new()),
        }
    }
}

impl Transport for Capture {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        self.payloads
            .lock()
            .expect("payload log")
            .push(payload.to_bytes());
        self.state
            .lock()
            .expect("state log")
            .push(payload.state.clone());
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
            model: "capture".to_owned(),
            answers,
            input_tokens: 1,
            output_tokens: 1,
            request_attempts: 1,
            http_attempts: None,
            failed_attempts: sag2_json::Object::new(),
        })
    }
}

/// Answers the first request through a [`Capture`] and fails every later one
/// with the error it was built with.
struct FailsAfterFirstRound {
    answers: Capture,
    requests: Mutex<usize>,
    error: Mutex<Option<JudgeError>>,
}

impl FailsAfterFirstRound {
    fn new(error: JudgeError) -> Self {
        FailsAfterFirstRound {
            answers: Capture::new(),
            requests: Mutex::new(0),
            error: Mutex::new(Some(error)),
        }
    }

    /// Requests received so far.
    fn requests(&self) -> usize {
        *self.requests.lock().expect("request log")
    }
}

impl Transport for FailsAfterFirstRound {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        let mut requests = self.requests.lock().expect("request log");
        *requests += 1;
        if *requests == 1 {
            return self.answers.request(payload);
        }
        let mut error = self.error.lock().expect("error slot");
        Err(error
            .take()
            .expect("search kept asking after the failing round"))
    }
}

/// Runs a two-round search whose judge fails in the second round with
/// `failure`, and returns the error `search` gave back.
fn propagated_failure(index: &CorpusIndex, failure: JudgeError) -> JudgeError {
    let judge = BatchedJudge::new(FailsAfterFirstRound::new(failure));
    // Round one retrieves the two documents matching "Anchor".  Three
    // expansion terms let its seed ("Anchor birthplace depicts the town.")
    // reach documents that do not, so round two does call the judge.
    let result = search(
        index,
        &judge,
        "Anchor",
        &SearchOptions {
            candidate_k: 3,
            seed_k: 1,
            max_hops: 1,
            expansion_term_limit: 3,
            context: None,
            query_mode: QueryMode::Lexical,
            scope: None,
            final_ranking: FinalRanking::Dpp,
            cancel: None,
        },
    );
    assert_eq!(
        judge.transport().requests(),
        2,
        "the failure must be the second round, the last"
    );
    let Err(error) = result else {
        panic!("search returned a result although a judge round failed");
    };
    let SearchError::Judge(error) = error else {
        panic!("a failed judge round must be SearchError::Judge, got {error:?}");
    };
    error
}

/// A judge round that fails ends the search with the transport's error -
/// variant and data unchanged - instead of a result built from the rounds
/// that did succeed.
#[test]
fn a_failed_judge_round_fails_the_search_with_the_transport_error() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    /// The `Retry-After` the failing response carried.
    const WAIT: Duration = Duration::from_secs(9);

    let failure = JudgeError::ClientClosed { attempt: 7 };
    let got = propagated_failure(&index, failure);
    assert!(
        matches!(got, JudgeError::ClientClosed { attempt: 7 }),
        "search must return the transport's error unchanged, got {got:?}"
    );

    let failure = JudgeError::Retryable {
        status: 503,
        attempt: 4,
        retry_after: Some(WAIT),
    };
    let got = propagated_failure(&index, failure);
    assert!(
        matches!(
            got,
            JudgeError::Retryable {
                status: 503,
                attempt: 4,
                retry_after: Some(WAIT)
            }
        ),
        "search must return the transport's error unchanged, got {got:?}"
    );

    let failure = JudgeError::Transport {
        kind: TransportKind::Timeout,
        attempt: 4,
    };
    let got = propagated_failure(&index, failure);
    assert!(
        matches!(
            got,
            JudgeError::Transport {
                kind: TransportKind::Timeout,
                attempt: 4
            }
        ),
        "search must return the transport's error unchanged, got {got:?}"
    );

    let failure = JudgeError::Transport {
        kind: TransportKind::Connection,
        attempt: 3,
    };
    let got = propagated_failure(&index, failure);
    assert!(
        matches!(
            got,
            JudgeError::Transport {
                kind: TransportKind::Connection,
                attempt: 3
            }
        ),
        "search must return the transport's error unchanged, got {got:?}"
    );

    let failure = JudgeError::Fatal {
        reason: FatalReason::Status { status: 401 },
    };
    let got = propagated_failure(&index, failure);
    assert!(
        matches!(
            got,
            JudgeError::Fatal {
                reason: FatalReason::Status { status: 401 }
            }
        ),
        "search must return the transport's error unchanged, got {got:?}"
    );

    let failure = JudgeError::Fatal {
        reason: FatalReason::UndecodableBody,
    };
    let got = propagated_failure(&index, failure);
    assert!(
        matches!(
            got,
            JudgeError::Fatal {
                reason: FatalReason::UndecodableBody
            }
        ),
        "search must return the transport's error unchanged, got {got:?}"
    );

    let failure = JudgeError::Cancelled;
    let got = propagated_failure(&index, failure);
    assert!(
        matches!(got, JudgeError::Cancelled),
        "search must return the transport's error unchanged, got {got:?}"
    );
}

/// The model a caller names is the model the request bytes carry; `new` keeps
/// the fixtures' name, which Gate C pins byte for byte.
#[test]
fn with_model_names_the_model_in_the_request() {
    let judge = BatchedJudge::with_model(Capture::new(), "typesafe/jev-1.13");
    let candidates = vec![candidate(
        1,
        "Anchor",
        "Anchor birthplace depicts the town.",
    )];
    judge
        .score("Anchor", &candidates, &[], None)
        .expect("score");
    let sent = judge.transport().payloads.lock().expect("payload log")[0].clone();
    let request: serde_json::Value = serde_json::from_slice(&sent).expect("request JSON");
    assert_eq!(request["model"], "typesafe/jev-1.13");
}

#[test]
fn context_state_uses_the_history_branches_in_reference_order() {
    let judge = BatchedJudge::new(Capture::new());
    let mut evidence = vec![candidate(2, "Earlier", "Earlier passage")];
    evidence[0].previous_jev_score = Some(0.4);
    let context = SearchContext {
        original_question: "Where was Anchor born?".to_owned(),
        evidence: vec![candidate(1, "FromContext", "Context passage")],
        search_history: vec![Value::Str("prior round".to_owned())],
        previous_decisions: Value::Str("tentative".to_owned()),
    };
    let candidates = vec![candidate(3, "New", "New passage")];
    let (scored, _usage) = judge
        .score("follow-up", &candidates, &evidence, Some(&context))
        .expect("score");
    assert_eq!(scored.len(), 1);
    let raw = judge.transport().state.lock().expect("state")[0].clone();
    // serde_json sorts object keys, so the insertion-order contract is checked
    // against the serialised string, which is what the payload carries.
    let mut cursor = 0;
    for key in [
        "original_question",
        "previously_retrieved_evidence",
        "current_search_query",
        "retrieval_history",
        "previous_decisions",
        "history_note",
        "evidence_score_note",
    ] {
        let needle = format!("\"{key}\":");
        let position = raw[cursor..]
            .find(&needle)
            .unwrap_or_else(|| panic!("{key} is missing or out of order in {raw}"))
            + cursor;
        cursor = position;
    }
    let state: serde_json::Value = serde_json::from_str(&raw).expect("state JSON");
    assert_eq!(state["original_question"], "Where was Anchor born?");
    assert_eq!(state["current_search_query"], "follow-up");
    let rows = state["previously_retrieved_evidence"]
        .as_array()
        .expect("evidence array");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["passage_id"], 1);
    assert_eq!(rows[1]["passage_id"], 2);
    // The `previous_jev_score` branch writes the note only for `evidence`.
    assert!(state["evidence_score_note"]
        .as_str()
        .expect("note")
        .contains("tentative judgments"));
}

/// `QueryMode::Phrase3` is opt-in (`SearchOptions::default()` is `Lexical`),
/// and `search` must hand it to `match_query_with` instead of always building
/// the lexical expression.
///
/// The assertion is on the expression's own output, not on a frozen payload: a
/// whitespace-free Han query is the one shape whose `Phrase3` expression adds a
/// real phrase term on this fixture, and the resulting score is what separates
/// the two modes.  Anything that drops the mode (or resets it to `Lexical`)
/// makes the fixture's scores indistinguishable and fails the test.
#[test]
fn phrase3_query_mode_reaches_retrieval() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let query = "北京大学";
    let lexical = index
        .match_query_with(QueryMode::Lexical, query)
        .expect("the lexical expression");
    let phrase3 = index
        .match_query_with(QueryMode::Phrase3, query)
        .expect("the phrase3 expression");
    assert_ne!(
        lexical, phrase3,
        "the fixture must distinguish the two query modes"
    );
    // Phrase3's shape: it quotes at least one multi-token phrase that the
    // lexical expression does not contain.  Both sides are read off the two
    // expressions, so this fails if `Phrase3` stops emitting its phrase term;
    // a frozen literal would only ever test itself.
    let mut rest = phrase3.as_str();
    let mut phrases = Vec::new();
    while let Some(start) = rest.find('"') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('"') else { break };
        phrases.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    assert!(
        phrases
            .iter()
            .any(|phrase| phrase.split_whitespace().count() > 1 && !lexical.contains(phrase)),
        "phrase3 must quote a multi-token phrase the lexical expression lacks: \
         lexical {lexical:?}, phrase3 {phrase3:?}"
    );

    let excluded = std::collections::BTreeSet::new();
    let expected = index
        .retrieve(&phrase3, &excluded, 100, None)
        .expect("retrieve the phrase3 expression");
    let ignored = index
        .retrieve(&lexical, &excluded, 100, None)
        .expect("retrieve the lexical expression");
    assert!(!expected.is_empty(), "the fixture query must match");
    assert_eq!(expected[0].id, ignored[0].id);
    assert_ne!(
        expected[0].score, ignored[0].score,
        "the phrase term must change the score, or the mode would be unobservable"
    );

    let judge = BatchedJudge::new(OracleJudge::new());
    let result = search(
        &index,
        &judge,
        query,
        &SearchOptions {
            max_hops: 0,
            query_mode: QueryMode::Phrase3,
            ..SearchOptions::default()
        },
    )
    .expect("search");
    // `baseline` is hop 0's BM25 order before any judge touched it, i.e. what
    // `retrieve` returned for the expression `search` built.
    let retrieved: Vec<i64> = result
        .baseline
        .iter()
        .map(|candidate| candidate.hit.id)
        .collect();
    assert_eq!(
        retrieved,
        expected.iter().map(|hit| hit.id).collect::<Vec<_>>(),
        "search must retrieve with the phrase3 expression"
    );
    assert_eq!(result.baseline[0].hit.score, expected[0].score);
    assert!(!result.candidates.is_empty());
    assert!(result
        .candidates
        .iter()
        .all(|candidate| candidate.jev_model.as_deref() == Some("oracle-jev")));
}

#[test]
fn the_library_does_not_cap_query_length() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let judge = BatchedJudge::new(OracleJudge::new());
    let query = "a".repeat(2001);
    let result = search(
        &index,
        &judge,
        &query,
        &SearchOptions {
            max_hops: 0,
            ..SearchOptions::default()
        },
    );
    assert!(
        result.is_ok(),
        "the CLI's 2000-character cap must not live in search(): {result:?}"
    );
}

/// Two documents that share no term with [`corpus`], for a mid-search rebuild.
fn other_corpus() -> Vec<Document<'static>> {
    vec![
        Document {
            title: "Epsilon",
            text: "Epsilon zeta eta theta.",
            path: None,
            idx: sag2::DocumentIdx::Absent,
        },
        Document {
            title: "Zeta",
            text: "Zeta eta theta epsilon.",
            path: None,
            idx: sag2::DocumentIdx::Absent,
        },
    ]
}

/// Answers through the oracle and trips `token` once its first round is scored,
/// so the cancellation lands between the first hop and the second.
struct CancelAfterOneRound {
    answers: BatchedJudge<Capture>,
    token: CancelToken,
    rounds: Mutex<usize>,
}

impl CancelAfterOneRound {
    fn new(token: CancelToken) -> Self {
        CancelAfterOneRound {
            answers: BatchedJudge::new(Capture::new()),
            token,
            rounds: Mutex::new(0),
        }
    }
}

impl Judge for CancelAfterOneRound {
    fn score(
        &self,
        query: &str,
        candidates: &[Candidate],
        evidence: &[Candidate],
        context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        let scored = self.answers.score(query, candidates, evidence, context)?;
        let mut rounds = self.rounds.lock().expect("round log");
        *rounds += 1;
        if *rounds == 1 {
            self.token.cancel();
        }
        Ok(scored)
    }
}

/// Rebuilds the same path from another corpus inside the first judged round.
///
/// The hop that follows must not retrieve from the new file while the rounds
/// already scored describe the old one.
struct RebuildDuringFirstRound {
    answers: BatchedJudge<Capture>,
    path: PathBuf,
    rebuilt: Mutex<bool>,
}

impl RebuildDuringFirstRound {
    fn new(path: PathBuf) -> Self {
        RebuildDuringFirstRound {
            answers: BatchedJudge::new(Capture::new()),
            path,
            rebuilt: Mutex::new(false),
        }
    }
}

impl Judge for RebuildDuringFirstRound {
    fn score(
        &self,
        query: &str,
        candidates: &[Candidate],
        evidence: &[Candidate],
        context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        let mut rebuilt = self.rebuilt.lock().expect("rebuild log");
        if !*rebuilt {
            *rebuilt = true;
            let documents = other_corpus();
            let (index, _) = CorpusIndex::open(&self.path, &documents, "corpus-b", index_options())
                .expect("rebuild the index from another corpus");
            drop(index);
        }
        drop(rebuilt);
        self.answers.score(query, candidates, evidence, context)
    }
}

/// A token tripped before the search starts ends it typed, before any round
/// runs: the caller asked for no result, not for a partial one.
#[test]
fn a_cancelled_search_returns_the_typed_error_before_the_first_hop() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let token = CancelToken::new();
    token.cancel();
    let judge = BatchedJudge::new(Capture::new());
    let result = search(
        &index,
        &judge,
        "Anchor",
        &SearchOptions {
            cancel: Some(token),
            max_hops: 1,
            ..SearchOptions::default()
        },
    );
    let Err(error) = result else {
        panic!("a cancelled search must not return a result");
    };
    assert!(
        matches!(error, SearchError::Cancelled),
        "a tripped token is SearchError::Cancelled, got {error:?}"
    );
    assert!(
        judge
            .transport()
            .payloads
            .lock()
            .expect("payload log")
            .is_empty(),
        "no judge round may run after the token was tripped"
    );
}

/// A token tripped while the first round is still running stops the search at
/// the second hop's boundary: the round that ran is discarded, and the round
/// that would have run never asks the judge.
#[test]
fn a_cancel_after_one_round_stops_before_the_next_hop() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let token = CancelToken::new();
    let judge = CancelAfterOneRound::new(token.clone());
    // The propagated-failure test pins that this configuration reaches a
    // second judged round, so the cancellation is what stops it here.
    let result = search(
        &index,
        &judge,
        "Anchor",
        &SearchOptions {
            candidate_k: 3,
            seed_k: 1,
            max_hops: 1,
            expansion_term_limit: 3,
            cancel: Some(token.clone()),
            ..SearchOptions::default()
        },
    );
    let Err(error) = result else {
        panic!("a cancelled search must not return a result");
    };
    assert!(
        matches!(error, SearchError::Cancelled),
        "a tripped token is SearchError::Cancelled, got {error:?}"
    );
    assert_eq!(*judge.rounds.lock().expect("round log"), 1);
}

/// A rebuild between the first round and the next hop is refused typed; the
/// search never returns rows scored against the old file with the new one's.
#[test]
fn a_rebuilt_index_between_hops_is_refused_instead_of_mixed() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("search.sqlite");
    let index = open_index(directory.path());
    let judge = RebuildDuringFirstRound::new(path);
    let result = search(
        &index,
        &judge,
        "Anchor",
        &SearchOptions {
            candidate_k: 3,
            seed_k: 1,
            max_hops: 1,
            expansion_term_limit: 3,
            ..SearchOptions::default()
        },
    );
    let Err(error) = result else {
        panic!("a search must not mix two index generations");
    };
    assert!(
        matches!(error, SearchError::IndexChanged),
        "a changed generation is SearchError::IndexChanged, got {error:?}"
    );
    assert!(*judge.rebuilt.lock().expect("rebuild log"));
}

/// `SearchOptions::scope` reaches every hop: the hop-0 retrieval and every
/// expansion hop are filtered by the same document set, while the expansion
/// terms themselves still come from corpus-wide statistics.
#[test]
fn a_scope_restricts_every_retrieval_hop() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index = open_index(directory.path());
    let judge = BatchedJudge::new(OracleJudge::new());
    let scope: Arc<[i64]> = vec![1, 3].into();
    let result = search(
        &index,
        &judge,
        "Anchor",
        &SearchOptions {
            candidate_k: 5,
            seed_k: 1,
            max_hops: 2,
            expansion_term_limit: 10,
            scope: Some(scope),
            ..SearchOptions::default()
        },
    )
    .expect("search");
    let mut expanded_documents = Vec::new();
    for entry in &result.trace {
        let sag2::TraceEntry::Retrieval(trace) = entry else {
            continue;
        };
        if trace.hop > 0 {
            expanded_documents.extend(trace.candidate_document_ids.iter().copied());
        }
        assert!(
            trace
                .candidate_document_ids
                .iter()
                .all(|id| *id == 1 || *id == 3),
            "hop {} left the scope: {:?}",
            trace.hop,
            trace.candidate_document_ids
        );
        for query in &trace.expansion_queries {
            assert!(
                query
                    .selected
                    .iter()
                    .all(|selected| selected.document_id == 1 || selected.document_id == 3),
                "hop {}'s per-term selection left the scope",
                trace.hop
            );
        }
    }
    assert!(
        expanded_documents.contains(&3),
        "the expansion hop must reach document 3 inside the scope: {expanded_documents:?}"
    );
    assert!(!result.candidates.is_empty());
    assert!(
        result
            .candidates
            .iter()
            .all(|candidate| candidate.hit.document_id == 1 || candidate.hit.document_id == 3),
        "the final candidates stay inside the scope"
    );
}

/// A result shaped by hand, for the helpers that only read `candidates`.
fn search_result(candidates: Vec<Candidate>) -> sag2::SearchResult {
    sag2::SearchResult {
        candidates,
        baseline: Vec::new(),
        trace: Vec::new(),
        usage: sag2::Usage::default(),
        elapsed_ms: 0,
        algorithm: "SAG2",
    }
}

#[test]
fn the_product_preset_pins_the_four_w_knobs() {
    let product = SearchOptions::product();
    assert_eq!(product.candidate_k, 50);
    assert_eq!(product.seed_k, 10);
    assert_eq!(product.max_hops, 1);
    assert_eq!(product.expansion_term_limit, 20);
    assert_eq!(
        product,
        SearchOptions {
            candidate_k: 50,
            max_hops: 1,
            ..SearchOptions::default()
        },
        "the preset changes only the four product knobs"
    );

    // `Default` keeps P's values: the preset must not become the reference.
    let reference = SearchOptions::default();
    assert_eq!(reference.candidate_k, sag2::DEFAULT_CANDIDATE_K);
    assert_eq!(reference.seed_k, sag2::DEFAULT_SEED_K);
    assert_eq!(reference.max_hops, sag2::DEFAULT_MAX_HOPS);
    assert_eq!(
        reference.expansion_term_limit,
        sag2::DEFAULT_EXPANSION_TERM_LIMIT
    );
    assert_ne!(product, reference);
}

#[test]
fn result_helpers_truncate_and_filter_without_reordering() {
    // Two documents contribute a second chunk, so first-appearance order and
    // duplicate collapsing are both observable.
    let mut first_again = candidate(4, "Anchor again", "a second passage");
    first_again.hit.document_id = 1;
    let mut second_again = candidate(5, "Multiple again", "another second passage");
    second_again.hit.document_id = 2;
    let result = search_result(vec![
        candidate(1, "Anchor", "first"),
        candidate(2, "Multiple", "second"),
        candidate(3, "Bridge", "third"),
        first_again,
        second_again,
    ]);

    let top: Vec<i64> = result.top(2).iter().map(|item| item.hit.id).collect();
    assert_eq!(top, [1, 2], "top() keeps the result order");
    assert_eq!(result.top(99).len(), 5, "a past-the-end limit keeps all");
    assert!(result.top(0).is_empty());

    let distinct: Vec<i64> = result
        .distinct_files(99)
        .iter()
        .map(|item| item.hit.id)
        .collect();
    assert_eq!(distinct, [1, 2, 3], "one chunk per document, first seen");
    let documents: Vec<i64> = result
        .distinct_files(99)
        .iter()
        .map(|item| item.hit.document_id)
        .collect();
    assert_eq!(documents, [1, 2, 3]);
    let two_files: Vec<i64> = result
        .distinct_files(2)
        .iter()
        .map(|item| item.hit.id)
        .collect();
    assert_eq!(two_files, [1, 2], "limit counts documents");
    assert!(result.distinct_files(0).is_empty());
}
