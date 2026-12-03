//! Gate C (search, design §1.3) and its two fixtures.
//!
//! `search`: every case of `search.jsonl.gz` runs under `BatchedJudge<OracleJudge>`
//! and is compared as design §1.3 requires - the request payload bytes (C-1)
//! and the result object (C-2).
//!
//! `journal`: the same cases run again under `BatchedJudge<ReplayTransport>` over
//! `golden/journal`, each under its own `endpoint`.  Every payload the port
//! sends must find its record (`hits == requests`), its bytes must be the
//! golden's (C-1's comparator) and the replayed result must equal the golden
//! (C-2's comparator).  The committed journal's answers are oracle-derived,
//! not a provider's (design §7.2, decision record of 2026-11-24).  A miss
//! (`JudgeError::DataGap`) is a data gap - exit 3, the digest named: the port
//! sent a payload the reference never sent.  Any other error of the replay
//! fails the case (exit 2) with the error's text; a missing or empty journal
//! directory is a data gap (exit 3), named in the output.  `--fixtures journal`
//! alone runs only the replay; `--fixtures search,journal` runs both passes
//! and leaves the search output unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;

use sag2_index::{CorpusIndex, Profile};
use serde::{Deserialize, Serialize};

use super::preflight::{preflight, verify_manifest_files, SQLITE_ALLOWLIST};
use super::report::{
    failures_empty, push_gate_failure, write_report, Failure, GateFailures, MAX_FAILURES,
};
use super::values::{compare_json_exact, display_text, gunzip, hex_bits, sha256_hex};
use super::Options;

/// The manifest's Gate C section.
#[derive(Deserialize)]
pub(super) struct SearchSpec {
    cases: usize,
    corpora: usize,
    payloads: usize,
    endpoint: String,
    golden: String,
    corpus_golden: String,
}

/// One `search_corpus.jsonl` line: the corpus and the index parameters a case
/// runs against.
#[derive(Deserialize)]
struct SearchCorpus {
    fixture: String,
    fingerprint: String,
    chunk_chars: usize,
    corpus: Vec<SearchDocument>,
}

#[derive(Deserialize)]
struct SearchDocument {
    title: String,
    text: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    idx: Option<String>,
}

/// The resolved `search_sag2` options a case ran with.
#[derive(Deserialize)]
struct SearchOptionsGolden {
    candidate_k: usize,
    seed_k: usize,
    max_hops: u8,
    expansion_term_limit: usize,
}

/// One recorded `context` argument (multi-turn state, `sag2.py:939`).
#[derive(Deserialize)]
struct SearchContextGolden {
    original_question: String,
    evidence: Vec<ContextEvidence>,
    search_history: Vec<serde_json::Value>,
    previous_decisions: serde_json::Value,
}

/// One `context["evidence"]` entry: the fields the judge's state reads.
#[derive(Deserialize)]
struct ContextEvidence {
    id: i64,
    title: String,
    heading: String,
    content: String,
}

/// One `search.jsonl.gz` line.  C-1 compares `payloads`/`payloads_sha256`; C-2
/// compares the result fields, which are kept as untyped JSON because they are
/// compared field by field (`compare_json_exact`) rather than deserialised.
#[derive(Deserialize)]
struct SearchCase {
    case_id: String,
    fixture: String,
    index_workers: usize,
    query: String,
    options: SearchOptionsGolden,
    endpoint: String,
    payloads: Vec<String>,
    payloads_sha256: Vec<String>,
    ranked_ids: Vec<i64>,
    ranked_scores_bits: Vec<String>,
    baseline_ids: Vec<i64>,
    /// The full returned candidates (W-1/S-2): identity, hop, fusion/jev,
    /// text and spans.  Always present from exporter 0.8.2 on.
    ranked_candidates: serde_json::Value,
    #[serde(default)]
    context: Option<SearchContextGolden>,
    trace: serde_json::Value,
    jev_usage: serde_json::Value,
    algorithm: String,
}

fn read_search_cases(options: &Options, spec: &SearchSpec) -> Result<Vec<SearchCase>, String> {
    let path = options.golden.join(&spec.golden);
    let compressed =
        fs::read(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let data = gunzip(&path, &compressed)?;
    let text = String::from_utf8(data)
        .map_err(|error| format!("{} is not UTF-8: {error}", path.display()))?;
    let mut cases = Vec::new();
    for line in text.lines() {
        let case: SearchCase =
            serde_json::from_str(line).map_err(|error| format!("{}: {error}", path.display()))?;
        if case.payloads.len() != case.payloads_sha256.len() {
            return Err(format!(
                "{}: case {} has {} payloads but {} digests",
                path.display(),
                case.case_id,
                case.payloads.len(),
                case.payloads_sha256.len()
            ));
        }
        if case.ranked_ids.len() != case.ranked_scores_bits.len() {
            return Err(format!(
                "{}: case {} has {} ranked ids but {} scores",
                path.display(),
                case.case_id,
                case.ranked_ids.len(),
                case.ranked_scores_bits.len()
            ));
        }
        if case.algorithm != "SAG2" {
            return Err(format!(
                "{}: case {} says algorithm {:?}, not SAG2",
                path.display(),
                case.case_id,
                case.algorithm
            ));
        }
        if !case.trace.is_array() || !case.jev_usage.is_object() {
            return Err(format!(
                "{}: case {} has a malformed trace or jev_usage",
                path.display(),
                case.case_id
            ));
        }
        if case.endpoint != spec.endpoint {
            return Err(format!(
                "{}: case {} endpoints {:?} and {:?} disagree",
                path.display(),
                case.case_id,
                case.endpoint,
                spec.endpoint
            ));
        }
        cases.push(case);
    }
    Ok(cases)
}

fn read_search_corpora(
    options: &Options,
    spec: &SearchSpec,
) -> Result<BTreeMap<String, SearchCorpus>, String> {
    let path = options.golden.join(&spec.corpus_golden);
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut corpora = BTreeMap::new();
    for line in text.lines() {
        let corpus: SearchCorpus =
            serde_json::from_str(line).map_err(|error| format!("{}: {error}", path.display()))?;
        corpora.insert(corpus.fixture.clone(), corpus);
    }
    Ok(corpora)
}

/// `sag2.py:1036-1043` as the golden's C-2 shape.
fn search_result_value(result: &sag2::SearchResult) -> serde_json::Value {
    serde_json::json!({
        "ranked_ids": result.candidates.iter().map(|c| c.hit.id).collect::<Vec<_>>(),
        "ranked_scores_bits": result
            .candidates
            .iter()
            .map(|c| hex_bits(c.jev_score))
            .collect::<Vec<_>>(),
        "baseline_ids": result.baseline.iter().map(|c| c.hit.id).collect::<Vec<_>>(),
        "ranked_candidates": result
            .candidates
            .iter()
            .map(|candidate| serde_json::json!({
                "id": candidate.hit.id,
                "document_id": candidate.hit.document_id,
                "hop": candidate.hop,
                "fusion_score_bits": hex_bits(candidate.fusion_score),
                "jev_model": candidate.jev_model,
                "title": candidate.hit.title,
                "heading": candidate.hit.heading,
                "content": candidate.hit.content,
                "spans": candidate.hit.spans,
                "characters": candidate.hit.characters,
                "source_id": candidate.hit.source_id,
                "full_doc": candidate.hit.full_doc,
            }))
            .collect::<Vec<_>>(),
        "trace": result.trace.iter().map(trace_entry_value).collect::<Vec<_>>(),
        "jev_usage": search_usage_value(&result.usage),
        "algorithm": result.algorithm,
    })
}

fn trace_entry_value(entry: &sag2::TraceEntry) -> serde_json::Value {
    match entry {
        sag2::TraceEntry::Retrieval(trace) => serde_json::json!({
            "stage": trace.stage,
            "hop": trace.hop,
            "count": trace.count,
            "candidate_document_ids": trace.candidate_document_ids,
            "candidate_ids": trace.candidate_ids,
            "terms": trace.terms,
            "term_scores": trace.term_scores.iter().map(term_score_value).collect::<Vec<_>>(),
            "expansion_queries": trace.expansion_queries.iter().map(expansion_query_value).collect::<Vec<_>>(),
        }),
        sag2::TraceEntry::Judge(trace) => serde_json::json!({
            "stage": "jev",
            "hop": trace.hop,
            "count": trace.count,
            "carried_seed_count": trace.carried_seed_count,
            "protected_bm25_count": trace.protected_bm25_count,
            "evidence_ids": trace.evidence_ids,
            "scores": trace
                .scores
                .iter()
                .map(|score| serde_json::json!({"id": score.id, "score_bits": hex_bits(score.score)}))
                .collect::<Vec<_>>(),
            "batches": trace.batches.iter().map(batch_value).collect::<Vec<_>>(),
        }),
    }
}

fn term_score_value(term: &sag2::ExpansionTerm) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert("term".to_owned(), serde_json::json!(term.term));
    object.insert(
        "score_bits".to_owned(),
        serde_json::json!(hex_bits(term.score)),
    );
    object.insert(
        "unweighted_score_bits".to_owned(),
        serde_json::json!(hex_bits(term.unweighted_score)),
    );
    object.insert(
        "seed_weight_bits".to_owned(),
        serde_json::json!(hex_bits(term.seed_weight)),
    );
    object.insert(
        "seed_jev_score_bits".to_owned(),
        serde_json::json!(hex_bits(term.seed_jev_score)),
    );
    object.insert(
        "term_frequency".to_owned(),
        serde_json::json!(term.term_frequency),
    );
    object.insert(
        "document_frequency".to_owned(),
        serde_json::json!(term.document_frequency),
    );
    object.insert(
        "query_context_score_bits".to_owned(),
        serde_json::json!(hex_bits(term.query_context_score)),
    );
    object.insert(
        "seed_document_id".to_owned(),
        serde_json::json!(term.seed_document_id),
    );
    object.insert("kind".to_owned(), serde_json::json!(term.kind.as_str()));
    if let Some(name) = &term.name {
        object.insert("name".to_owned(), serde_json::json!(name));
    }
    serde_json::Value::Object(object)
}

fn expansion_query_value(query: &sag2::ExpansionQuery) -> serde_json::Value {
    serde_json::json!({
        "term": query.term,
        "term_rank": query.term_rank,
        "kind": query.kind.as_str(),
        "match_expression": query.match_expression,
        "ranking_expression": query.ranking_expression,
        "retrieved_count": query.retrieved_count,
        "selected": query
            .selected
            .iter()
            .map(|selected| serde_json::json!({
                "document_id": selected.document_id,
                "bm25_rank": selected.bm25_rank,
                "bm25_score_bits": hex_bits(selected.bm25_score),
            }))
            .collect::<Vec<_>>(),
    })
}

fn batch_value(batch: &sag2::BatchDetail) -> serde_json::Value {
    serde_json::json!({
        "candidate_count": batch.candidate_count,
        "estimated_input_tokens": batch.estimated_input_tokens,
        "request_attempts": batch.request_attempts,
        "http_attempts": batch.http_attempts,
        "failed_attempts": json_from_sag2(&sag2_json::Value::Object(batch.failed_attempts.clone())),
        "input_tokens": batch.input_tokens,
        "output_tokens": batch.output_tokens,
        "model": batch.model,
    })
}

fn search_usage_value(usage: &sag2::Usage) -> serde_json::Value {
    let batches: Vec<serde_json::Value> = usage
        .batches
        .iter()
        .map(|batch| {
            let mut value = batch_value(&batch.detail);
            value
                .as_object_mut()
                .expect("batch_value is an object")
                .insert("hop".to_owned(), serde_json::json!(batch.hop));
            value
        })
        .collect();
    serde_json::json!({
        "requests": usage.requests,
        "judgments": usage.judgments,
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "batches": batches,
    })
}

fn json_from_sag2(value: &sag2_json::Value) -> serde_json::Value {
    serde_json::from_str(&sag2_json::compact_json(value)).expect("sag2-json output is valid JSON")
}

/// The inverse of [`json_from_sag2`], for the `context` fields the judge
/// carries verbatim into the payload.
///
/// `serde_json::Map` is a `BTreeMap` here (`preserve_order` is off), so parsing
/// the golden loses the source order.  That is intentional: the exporter writes
/// these objects with alphabetical keys, which is the order the verifier then
/// rebuilds, matching the reference's insertion order in the payload bytes.
fn json_to_sag2(value: &serde_json::Value) -> sag2_json::Value {
    match value {
        serde_json::Value::Null => sag2_json::Value::Null,
        serde_json::Value::Bool(flag) => sag2_json::Value::Bool(*flag),
        serde_json::Value::Number(number) => match number.as_i64() {
            Some(integer) => sag2_json::Value::Int(integer),
            None => sag2_json::Value::Float(
                number
                    .as_f64()
                    .expect("a JSON number that is not an i64 is an f64"),
            ),
        },
        serde_json::Value::String(text) => sag2_json::Value::Str(text.clone()),
        serde_json::Value::Array(items) => {
            sag2_json::Value::Array(items.iter().map(json_to_sag2).collect())
        }
        serde_json::Value::Object(entries) => {
            let mut object = sag2_json::Object::new();
            for (key, item) in entries {
                object.insert(key.clone(), json_to_sag2(item));
            }
            sag2_json::Value::Object(object)
        }
    }
}

/// Rebuild the `context` argument from its golden form.  Only the state-facing
/// fields are used; `hop`/scores are fixed because the reference's context
/// evidence is informational, not ranked.
fn search_context(golden: &SearchContextGolden) -> sag2::SearchContext {
    sag2::SearchContext {
        original_question: golden.original_question.clone(),
        evidence: golden
            .evidence
            .iter()
            .map(|entry| sag2::Candidate {
                hit: sag2::Hit {
                    id: entry.id,
                    document_id: entry.id,
                    title: entry.title.clone(),
                    heading: entry.heading.clone(),
                    content: entry.content.clone(),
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
            })
            .collect(),
        search_history: golden.search_history.iter().map(json_to_sag2).collect(),
        previous_decisions: json_to_sag2(&golden.previous_decisions),
    }
}

/// The first byte at which two payloads differ (the gate's failure evidence).
fn first_byte_difference(expected: &[u8], actual: &[u8]) -> Option<usize> {
    let common = expected.len().min(actual.len());
    for offset in 0..common {
        if expected[offset] != actual[offset] {
            return Some(offset);
        }
    }
    (expected.len() != actual.len()).then_some(common)
}

/// The JSON pointer of the first semantic difference, as design §1.3 asks for
/// (`/questions/candidate_12`).  Byte comparison remains the gate; this only
/// makes the failure readable.
fn first_json_pointer(expected: &str, actual: &str) -> Option<String> {
    let expected: serde_json::Value = serde_json::from_str(expected).ok()?;
    let actual: serde_json::Value = serde_json::from_str(actual).ok()?;
    pointer_difference("", &expected, &actual)
}

fn pointer_difference(
    prefix: &str,
    expected: &serde_json::Value,
    actual: &serde_json::Value,
) -> Option<String> {
    if expected == actual {
        return None;
    }
    match (expected, actual) {
        (serde_json::Value::Object(expected), serde_json::Value::Object(actual)) => {
            let mut keys: BTreeSet<&str> = expected.keys().map(String::as_str).collect();
            keys.extend(actual.keys().map(String::as_str));
            for key in keys {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                let pointer = format!("{prefix}/{escaped}");
                match (expected.get(key), actual.get(key)) {
                    (Some(left), Some(right)) => {
                        if let Some(found) = pointer_difference(&pointer, left, right) {
                            return Some(found);
                        }
                    }
                    _ => return Some(pointer),
                }
            }
            None
        }
        (serde_json::Value::Array(expected), serde_json::Value::Array(actual)) => {
            for position in 0..expected.len().max(actual.len()) {
                let pointer = format!("{prefix}/{position}");
                match (expected.get(position), actual.get(position)) {
                    (Some(left), Some(right)) => {
                        if let Some(found) = pointer_difference(&pointer, left, right) {
                            return Some(found);
                        }
                    }
                    _ => return Some(pointer),
                }
            }
            None
        }
        _ => Some(prefix.to_owned()),
    }
}

/// C-1: compare the payload count, every payload byte and every journal digest
/// (`sag2.py:49`).  Returns `(payloads, equal bytes, equal digests, diffs)`.
fn compare_payloads(
    case: &SearchCase,
    recorded: &[Vec<u8>],
    failures: &mut Vec<Failure>,
) -> (usize, usize, usize, usize) {
    let prefix = |index: usize| format!("payloads[{index}]");
    if recorded.len() != case.payloads.len() {
        push_gate_failure(
            failures,
            &case.case_id,
            "payloads.len",
            case.payloads.len().to_string(),
            recorded.len().to_string(),
        );
    }
    let mut diffs = usize::from(recorded.len() != case.payloads.len());
    let mut equal = 0_usize;
    let mut digests_equal = 0_usize;
    let compared = recorded.len().min(case.payloads.len());
    for (index, actual) in recorded.iter().enumerate().take(compared) {
        let expected = case.payloads[index].as_bytes();
        if expected == actual {
            equal += 1;
        } else {
            diffs += 1;
            let offset = first_byte_difference(expected, actual).unwrap_or(0);
            let pointer =
                first_json_pointer(&case.payloads[index], &String::from_utf8_lossy(actual))
                    .unwrap_or_else(|| "?".to_owned());
            push_gate_failure(
                failures,
                &case.case_id,
                format!("{} (byte {offset}, {pointer})", prefix(index)),
                display_text(&case.payloads[index]),
                display_text(&String::from_utf8_lossy(actual)),
            );
        }
        if let Some(expected_digest) = case.payloads_sha256.get(index) {
            let digest = payload_digest(&case.endpoint, actual);
            if &digest == expected_digest {
                digests_equal += 1;
            } else {
                diffs += 1;
                push_gate_failure(
                    failures,
                    &case.case_id,
                    format!("payloads_sha256[{index}]"),
                    expected_digest.clone(),
                    digest,
                );
            }
        }
    }
    (compared, equal, digests_equal, diffs)
}

/// `sha256(compact_json([endpoint, payload]))` (`model_api.py:48`): the
/// journal's key of `payload` posted to `endpoint`.
fn payload_digest(endpoint: &str, payload: &[u8]) -> String {
    let mut input = String::from("[");
    input.push_str(&sag2_json::compact_json(&sag2_json::Value::Str(
        endpoint.to_owned(),
    )));
    input.push(',');
    input.push_str(&String::from_utf8_lossy(payload));
    input.push(']');
    sha256_hex(input.as_bytes())
}

/// The options a case's search runs with, in both passes.
fn search_options(case: &SearchCase) -> sag2::SearchOptions {
    sag2::SearchOptions {
        candidate_k: case.options.candidate_k,
        seed_k: case.options.seed_k,
        max_hops: case.options.max_hops,
        expansion_term_limit: case.options.expansion_term_limit,
        context: case.context.as_ref().map(search_context),
        query_mode: sag2::QueryMode::Lexical,
        scope: None,
        final_ranking: sag2::FinalRanking::Dpp,
        cancel: None,
    }
}

/// The golden's C-2 half of a case: everything but the payloads.
fn expected_result(case: &SearchCase) -> serde_json::Value {
    serde_json::json!({
        "ranked_ids": case.ranked_ids,
        "ranked_scores_bits": case.ranked_scores_bits,
        "baseline_ids": case.baseline_ids,
        "ranked_candidates": case.ranked_candidates,
        "trace": case.trace,
        "jev_usage": case.jev_usage,
        "algorithm": case.algorithm,
    })
}

/// How many record files `directory` holds; none when it does not exist.
fn journal_record_count(directory: &Path) -> usize {
    fs::read_dir(directory)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".json"))
                .count()
        })
        .unwrap_or(0)
}

/// What one case's replay came to, for the report.
#[derive(Serialize)]
struct Replayed {
    case_id: String,
    requests: usize,
    hits: usize,
    passed: bool,
}

/// Gate C `journal` over the selected cases: every case's counts, the totals
/// of the summary line and the report, one line per divergence and the data
/// gaps, which end the run with exit 3.
#[derive(Default)]
struct Replay {
    cases: Vec<Replayed>,
    requests: usize,
    hits: usize,
    payloads: usize,
    bytes_equal: usize,
    digests_equal: usize,
    c1_passed: usize,
    c2_passed: usize,
    fixtures: BTreeMap<String, (usize, usize)>,
    divergences: Vec<String>,
    unsupported: Vec<String>,
}

impl Replay {
    fn passed(&self) -> usize {
        self.fixtures.values().map(|(_, passed)| passed).sum()
    }

    /// The report's `journal` section.
    fn report(&self) -> serde_json::Value {
        let cases = self.cases.len();
        let passed = self.passed();
        serde_json::json!({
            "cases": cases,
            "passed": passed,
            "failed": cases - passed,
            "requests": self.requests,
            "hits": self.hits,
            "payloads": self.payloads,
            "payload_bytes_equal": self.bytes_equal,
            "payload_digests_equal": self.digests_equal,
            "subchecks": {
                "c1_payloads": {"cases": cases, "passed": self.c1_passed},
                "c2_result": {"cases": cases, "passed": self.c2_passed},
            },
            "fixtures": self.fixtures.iter().map(|(fixture, (total, passed))| {
                serde_json::json!({"fixture": fixture, "cases": total, "passed": passed})
            }).collect::<Vec<_>>(),
            "replays": self.cases,
        })
    }
}

/// [`sag2_http::ReplayTransport`] counts its requests and its hits but keeps
/// no payload.  This hands every payload on and keeps its bytes, so the
/// replay is compared with the golden exactly as the search pass is (C-1's
/// comparator).
struct Recording<T> {
    inner: T,
    sent: Mutex<Vec<Vec<u8>>>,
}

impl<T> Recording<T> {
    fn payloads(&self) -> Vec<Vec<u8>> {
        self.sent
            .lock()
            .expect("the payload log is not poisoned")
            .clone()
    }
}

impl<T: sag2::Transport> sag2::Transport for Recording<T> {
    fn request(&self, payload: &sag2::Payload) -> Result<sag2::Response, sag2::JudgeError> {
        self.sent
            .lock()
            .expect("the payload log is not poisoned")
            .push(payload.to_bytes());
        self.inner.request(payload)
    }
}

/// The digests of the payloads sent to `endpoint`, as a bracketed list.
fn digest_list(endpoint: &str, sent: &[Vec<u8>]) -> String {
    let digests: Vec<String> = sent
        .iter()
        .map(|payload| payload_digest(endpoint, payload))
        .collect();
    format!("[{}]", digests.join(", "))
}

/// Gate C `journal`: every selected case's search again, under `BatchedJudge`
/// over the records of `directory` (`golden/journal/jev`) and the case's own
/// `endpoint`.  A miss is a data gap for `unsupported` - the port sent a
/// payload the reference never sent; any other error fails the case with the
/// error's text; a replayed search is compared with C-1's and C-2's
/// comparators, the failures' paths under `journal:`.
fn replay_cases(
    cases: &[&SearchCase],
    indexes: &BTreeMap<(String, usize), CorpusIndex>,
    directory: &Path,
    failures: &mut Vec<Failure>,
) -> Result<Replay, String> {
    let mut pass = Replay::default();
    for case in cases {
        let index = indexes
            .get(&(case.fixture.clone(), case.index_workers))
            .ok_or_else(|| format!("{}: its index was not built", case.case_id))?;
        let judge = sag2::BatchedJudge::new(Recording {
            inner: sag2_http::ReplayTransport::new(directory, &case.endpoint),
            sent: Mutex::new(Vec::new()),
        });
        let result = sag2::search(index, &judge, &case.query, &search_options(case));
        let transport = judge.transport();
        let (requests, hits) = (transport.inner.requests(), transport.inner.hits());
        let sent = transport.payloads();
        let mut divergence = None;
        match result {
            Ok(result) => {
                let mut found = Vec::new();
                let (compared, equal, digests, c1_diffs) =
                    compare_payloads(case, &sent, &mut found);
                pass.payloads += compared;
                pass.bytes_equal += equal;
                pass.digests_equal += digests;
                pass.c1_passed += usize::from(c1_diffs == 0);
                let mut gate = GateFailures::new(&mut found);
                compare_json_exact(
                    &case.case_id,
                    "result",
                    &expected_result(case),
                    &search_result_value(&result),
                    &mut gate,
                );
                pass.c2_passed += usize::from(gate.diffs == 0);
                let diffs = c1_diffs + gate.diffs;
                if diffs > 0 {
                    divergence = Some(format!(
                        "{}: {diffs} difference(s) from the golden under the records {}",
                        case.case_id,
                        digest_list(&case.endpoint, &sent)
                    ));
                }
                for mut failure in found {
                    failure.path = format!("journal:{}", failure.path);
                    if failures.len() < MAX_FAILURES {
                        failures.push(failure);
                    }
                }
            }
            Err(error) => match error {
                sag2::SearchError::Judge(sag2::JudgeError::DataGap { .. }) => {
                    pass.unsupported.push(format!("{}: {error}", case.case_id));
                    divergence = Some(format!(
                        "{}: {error}; the port sent a payload the reference never sent",
                        case.case_id
                    ));
                }
                error => {
                    divergence = Some(format!(
                        "{}: the replayed search failed: {error}",
                        case.case_id
                    ));
                    push_gate_failure(
                        failures,
                        &case.case_id,
                        "journal",
                        "hits == requests, then a search equal to the golden",
                        error.to_string(),
                    );
                }
            },
        }
        let entry = pass
            .fixtures
            .entry(format!("{} w{}", case.fixture, case.index_workers))
            .or_insert((0, 0));
        entry.0 += 1;
        let passed = divergence.is_none();
        entry.1 += usize::from(passed);
        pass.requests += requests;
        pass.hits += hits;
        pass.cases.push(Replayed {
            case_id: case.case_id.clone(),
            requests,
            hits,
            passed,
        });
        pass.divergences.extend(divergence);
    }
    Ok(pass)
}

/// Gate C `search`: replay `search_sag2` under `OracleJudge` and compare both
/// halves design §1.3 requires - the request payload bytes (C-1) and the result
/// object (C-2).  `elapsed_ms` is the only excluded field and is declared in
/// the report.
pub(super) fn run_gate_c(options: &Options) -> Result<ExitCode, String> {
    let manifest = preflight(options)?;
    let spec = manifest
        .search
        .as_ref()
        .ok_or_else(|| "manifest has no search section".to_owned())?;
    verify_manifest_files(
        options,
        &manifest,
        &[spec.golden.as_str(), spec.corpus_golden.as_str()],
    )?;

    let corpora = read_search_corpora(options, spec)?;
    if corpora.len() != spec.corpora {
        return Err(format!(
            "golden inconsistency: {} holds {} corpora, manifest says {}",
            spec.corpus_golden,
            corpora.len(),
            spec.corpora
        ));
    }
    let cases = read_search_cases(options, spec)?;
    if cases.len() != spec.cases {
        return Err(format!(
            "golden inconsistency: {} holds {} cases, manifest says {}",
            spec.golden,
            cases.len(),
            spec.cases
        ));
    }
    let payload_total: usize = cases.iter().map(|case| case.payloads.len()).sum();
    if payload_total != spec.payloads {
        return Err(format!(
            "golden inconsistency: {} payloads recorded, manifest says {}",
            payload_total, spec.payloads
        ));
    }
    for case in &cases {
        if !corpora.contains_key(&case.fixture) {
            return Err(format!(
                "golden inconsistency: case {} uses corpus {} with no definition",
                case.case_id, case.fixture
            ));
        }
    }

    // `journal` names the replay pass; the other fixtures select the cases the
    // search pass runs on - all of them when `journal` is the only one named.
    let with_replay = options
        .fixtures
        .as_ref()
        .is_some_and(|fixtures| fixtures.iter().any(|fixture| fixture == "journal"));
    let selected: Vec<&SearchCase> = match &options.fixtures {
        None => cases.iter().collect(),
        Some(fixtures) => {
            for fixture in fixtures {
                if fixture != "journal"
                    && !matches!(fixture.as_str(), "search" | "C0" | "C3" | "C4")
                    && !fixture.starts_with("w")
                {
                    return Err(format!(
                        "gate C fixture {fixture} is not implemented; the search section \
                         covers search, journal, C0, C3 and C4"
                    ));
                }
            }
            let selectors: Vec<&str> = fixtures
                .iter()
                .map(String::as_str)
                .filter(|fixture| *fixture != "journal")
                .collect();
            if selectors.is_empty() {
                cases.iter().collect()
            } else {
                cases
                    .iter()
                    .filter(|case| {
                        let workers = format!("w{}", case.index_workers);
                        selectors.iter().any(|fixture| {
                            *fixture == "search" || *fixture == case.fixture || *fixture == workers
                        })
                    })
                    .collect()
            }
        }
    };
    // The search pass runs unless `journal` is the only fixture named.
    let with_search = options
        .fixtures
        .as_ref()
        .is_none_or(|fixtures| fixtures.iter().any(|fixture| fixture != "journal"));
    let selected: Vec<&SearchCase> = match &options.filter {
        None => selected,
        Some(filter) => selected
            .into_iter()
            .filter(|case| case.case_id.contains(filter.as_str()))
            .collect(),
    };
    // `ReplayTransport` reads `<journal>/jev/<digest>.json`.
    let journal = options.golden.join("journal");
    let journal_records = journal.join("jev");
    if with_replay && journal_record_count(&journal_records) == 0 {
        return Err(format!(
            "data gap: the journal directory {} is missing or holds no record; nothing to \
             replay",
            journal_records.display()
        ));
    }
    if selected.is_empty() {
        return Err(format!(
            "no Gate C cases selected from {}",
            options.golden.join(&spec.golden).display()
        ));
    }

    // `--index-dir` keeps the built indexes for inspection; without it they
    // live in a temporary directory that dies with the run.
    let temporary;
    let directory: PathBuf = match &options.index_dir {
        Some(directory) => {
            fs::create_dir_all(directory)
                .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;
            directory.clone()
        }
        None => {
            temporary = tempfile::tempdir()
                .map_err(|error| format!("cannot create the Gate C index directory: {error}"))?;
            temporary.path().to_path_buf()
        }
    };
    let mut indexes: BTreeMap<(String, usize), CorpusIndex> = BTreeMap::new();
    for case in &selected {
        let key = (case.fixture.clone(), case.index_workers);
        if indexes.contains_key(&key) {
            continue;
        }
        let corpus = corpora.get(&case.fixture).ok_or_else(|| {
            format!(
                "golden inconsistency: case {} uses corpus {} with no definition",
                case.case_id, case.fixture
            )
        })?;
        let documents: Vec<sag2_index::Document> = corpus
            .corpus
            .iter()
            .map(|document| sag2_index::Document {
                title: &document.title,
                text: &document.text,
                path: document.path.as_deref(),
                // `search_corpus.jsonl` only writes `idx` when the fixture
                // corpus had the key (`export_golden.py:1188`), so `None`
                // here is the absent-key shape.
                idx: match document.idx.as_deref() {
                    Some(text) => sag2_index::DocumentIdx::Text(text),
                    None => sag2_index::DocumentIdx::Absent,
                },
            })
            .collect();
        let path = directory.join(format!("{}-w{}.sqlite", case.fixture, case.index_workers));
        let (index, _) = sag2_index::CorpusIndex::open(
            &path,
            &documents,
            &corpus.fingerprint,
            sag2_index::IndexOptions {
                chunk_chars: corpus.chunk_chars,
                index_workers: case.index_workers,
                source_dir: None,
                profile: Profile::Sag2ZhV1,
                chunk_profile: Default::default(),
                dictionary_dir: None,
                rebuild: sag2_index::RebuildPolicy::Always,
                force: false,
                incremental: false,
            },
        )
        .map_err(|error| {
            format!(
                "cannot build the {} corpus at index_workers={}: {error}",
                case.fixture, case.index_workers
            )
        })?;
        indexes.insert(key, index);
    }
    println!(
        "gate C: {} cases, {} corpora, {} indexes built",
        selected.len(),
        corpora.len(),
        indexes.len()
    );

    let mut failures: Vec<Failure> = Vec::new();
    let mut per_fixture: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut payloads_compared = 0_usize;
    let mut payloads_equal = 0_usize;
    let mut digests_equal = 0_usize;
    let mut c1_passed = 0_usize;
    let mut c2_passed = 0_usize;
    let search_cases: Vec<&SearchCase> = if with_search {
        selected.clone()
    } else {
        Vec::new()
    };
    for case in &search_cases {
        let index = indexes
            .get(&(case.fixture.clone(), case.index_workers))
            .ok_or_else(|| format!("{}: its index was not built", case.case_id))?;
        let judge = sag2::BatchedJudge::new(sag2::OracleJudge::new());
        let options = search_options(case);
        let result = match sag2::search(index, &judge, &case.query, &options) {
            Ok(result) => result,
            Err(error) => {
                push_gate_failure(
                    &mut failures,
                    &case.case_id,
                    "search",
                    "Ok",
                    format!("{error}"),
                );
                let entry = per_fixture
                    .entry(format!("{} w{}", case.fixture, case.index_workers))
                    .or_insert((0, 0));
                entry.0 += 1;
                continue;
            }
        };
        let recorded = judge.transport().payloads();
        let (compared, equal, digests, c1_diffs) = compare_payloads(case, &recorded, &mut failures);
        payloads_compared += compared;
        payloads_equal += equal;
        digests_equal += digests;
        if c1_diffs == 0 {
            c1_passed += 1;
        }
        let expected = expected_result(case);
        let actual = search_result_value(&result);
        let mut gate = GateFailures::new(&mut failures);
        compare_json_exact(&case.case_id, "result", &expected, &actual, &mut gate);
        let c2_ok = gate.diffs == 0;
        if c2_ok {
            c2_passed += 1;
        }
        let entry = per_fixture
            .entry(format!("{} w{}", case.fixture, case.index_workers))
            .or_insert((0, 0));
        entry.0 += 1;
        if c1_diffs == 0 && c2_ok {
            entry.1 += 1;
        }
    }

    let passed: usize = per_fixture.values().map(|(_, passed)| passed).sum();
    if with_search {
        println!(
            "{:<12} {:>7} {:>7} {:>7}",
            "fixture", "cases", "passed", "failed"
        );
        for (fixture, (total, passed)) in &per_fixture {
            println!(
                "{:<12} {:>7} {:>7} {:>7}",
                fixture,
                total,
                passed,
                total - passed
            );
        }
        println!(
            "gate C: {} cases, {} passed, {} failed; C-1 {}/{} cases, {}/{} payload bytes, \
             {}/{} digests; C-2 {}/{} cases",
            selected.len(),
            passed,
            selected.len() - passed,
            c1_passed,
            selected.len(),
            payloads_equal,
            payloads_compared,
            digests_equal,
            payloads_compared,
            c2_passed,
            selected.len()
        );
    }
    for failure in failures.iter().take(10) {
        println!(
            "  {} {}: expected {}, got {}",
            failure.case_id, failure.path, failure.expected, failure.actual
        );
    }
    let mut replayed: Option<Replay> = None;
    if with_replay {
        let pass = replay_cases(&selected, &indexes, &journal, &mut failures)?;
        println!(
            "gate C (journal): {} cases, {}/{} hits, {} passed, {} failed",
            pass.cases.len(),
            pass.hits,
            pass.requests,
            pass.passed(),
            pass.cases.len() - pass.passed()
        );
        for divergence in &pass.divergences {
            println!("  {divergence}");
        }
        replayed = Some(pass);
    }

    // Only the replay ran: the gate's own counts are the replay's.
    let (reported, reported_passed) = match &replayed {
        Some(pass) if !with_search => (pass.cases.len(), pass.passed()),
        _ => (selected.len(), passed),
    };
    let mut gate = serde_json::json!({
        "cases": reported,
        "passed": reported_passed,
        "failed": reported - reported_passed,
    });
    if with_search {
        gate["payloads"] = serde_json::json!(payloads_compared);
        gate["payload_bytes_equal"] = serde_json::json!(payloads_equal);
        gate["payload_digests_equal"] = serde_json::json!(digests_equal);
        gate["subchecks"] = serde_json::json!({
            "c1_payloads": {"cases": selected.len(), "passed": c1_passed},
            "c2_result": {"cases": selected.len(), "passed": c2_passed},
        });
        gate["fixtures"] = serde_json::json!(per_fixture
            .iter()
            .map(|(fixture, (total, passed))| {
                serde_json::json!({"fixture": fixture, "cases": total, "passed": passed})
            })
            .collect::<Vec<_>>());
        gate["index_workers"] = serde_json::json!(indexes
            .keys()
            .map(|(fixture, workers)| {
                serde_json::json!({"fixture": fixture, "index_workers": workers})
            })
            .collect::<Vec<_>>());
    }
    if let Some(pass) = &replayed {
        gate["journal"] = pass.report();
    }
    // A miss in the journal: the data cannot be used (exit 3), not compared.
    let unsupported: &[String] = match &replayed {
        Some(pass) => &pass.unsupported,
        None => &[],
    };
    let report = serde_json::json!({
        "golden": {
            "dir": options.golden.display().to_string(),
            "generated_by": format!("export_golden.py@{}", manifest.generator_version),
            "python": manifest.python,
            "sqlite": manifest.sqlite,
            "runtime_sqlite": sag2_index::sqlite_version(),
            "reference": {
                "dir": options.reference.display().to_string(),
                "commit": manifest.reference.commit,
            },
        },
        "toolchain": {
            "sqlite_allowlist": SQLITE_ALLOWLIST,
            "jieba": manifest.jieba,
            "pyuca": manifest.pyuca,
            "unicode": manifest.unicode,
            "tiktoken": "o200k_base",
        },
        "tolerances": {"level": "S", "f64": "bits", "ids": "exact"},
        "gates": {"C": gate},
        "excluded_fields": ["elapsed_ms"],
        "excluded_checks": ["db_physical_bytes"],
        "failures": failures,
        "ulp_flips": [],
        "unsupported": unsupported,
    });
    write_report(&options.report, &report);

    Ok(if !unsupported.is_empty() {
        ExitCode::from(3)
    } else if failures_empty(&report) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::support::{
        assert_failures, committed_manifest, committed_options, opened, recorded, Seeded,
    };

    /// The first `"key":"value"` pair of a compact JSON object: the key and
    /// the byte offset of the value's first character.
    fn first_string_value(text: &str) -> (&str, usize) {
        let at = text.find("\":\"").expect("a string value");
        let key = text[..at].rfind('"').expect("a key") + 1;
        (&text[key..at], at + 3)
    }

    /// `text` with the ASCII character at `at` replaced: the text, and how
    /// a report's Debug quoting shows the changed and the committed text up
    /// to that character (the closing quote is not part of it).
    fn byte_changed(text: &str, at: usize) -> (String, String, String) {
        assert!(text.is_char_boundary(at + 1), "an ASCII byte at {at}");
        let mut changed = text.to_owned();
        changed.replace_range(
            at..at + 1,
            if text[at..].starts_with('X') {
                "Y"
            } else {
                "X"
            },
        );
        let shown = |text: &str| {
            let quoted = format!("{:?}", &text[..at + 1]);
            quoted.trim_end_matches('"').to_owned()
        };
        (changed.clone(), shown(&changed), shown(text))
    }

    /// The Gate C case with the fewest payloads: its JSON line, and what
    /// `search_sag2` records for it on an index of its corpus built as Gate C
    /// builds it.
    fn searched() -> (String, Vec<Vec<u8>>) {
        let directory = tempfile::tempdir().expect("index directory");
        let options = committed_options(directory.path());
        let spec = committed_manifest().search.expect("the search section");
        let path = options.golden.join(&spec.golden);
        let compressed = fs::read(&path).expect("the search golden");
        let text =
            String::from_utf8(gunzip(&path, &compressed).expect("decompress")).expect("UTF-8");
        let (line, case) = text
            .lines()
            .map(|line| {
                (
                    line.to_owned(),
                    serde_json::from_str::<SearchCase>(line).expect("a search case"),
                )
            })
            .min_by_key(|(_, case)| case.payloads.len())
            .expect("a case");
        let corpora = read_search_corpora(&options, &spec).expect("search corpora");
        let corpus = &corpora[&case.fixture];
        let documents: Vec<sag2_index::Document> = corpus
            .corpus
            .iter()
            .map(|document| sag2_index::Document {
                title: &document.title,
                text: &document.text,
                path: document.path.as_deref(),
                idx: match document.idx.as_deref() {
                    Some(text) => sag2_index::DocumentIdx::Text(text),
                    None => sag2_index::DocumentIdx::Absent,
                },
            })
            .collect();
        let path = directory.path().join("index.sqlite");
        let (index, _) = sag2_index::CorpusIndex::open(
            &path,
            &documents,
            &corpus.fingerprint,
            sag2_index::IndexOptions {
                chunk_chars: corpus.chunk_chars,
                index_workers: case.index_workers,
                source_dir: None,
                profile: Profile::Sag2ZhV1,
                chunk_profile: Default::default(),
                dictionary_dir: None,
                rebuild: sag2_index::RebuildPolicy::Always,
                force: false,
                incremental: false,
            },
        )
        .map_err(|error| format!("{error}"))
        .expect("build the corpus");
        let judge = sag2::BatchedJudge::new(sag2::OracleJudge::new());
        let search_options = sag2::SearchOptions {
            candidate_k: case.options.candidate_k,
            seed_k: case.options.seed_k,
            max_hops: case.options.max_hops,
            expansion_term_limit: case.options.expansion_term_limit,
            context: case.context.as_ref().map(search_context),
            query_mode: sag2::QueryMode::Lexical,
            scope: None,
            final_ranking: sag2::FinalRanking::Dpp,
            cancel: None,
        };
        sag2::search(&index, &judge, &case.query, &search_options).expect("search");
        (line, judge.transport().payloads())
    }

    #[test]
    fn compare_payloads_records_each_seeded_difference() {
        /// `(payloads, equal bytes, equal digests, diffs)`, as compared.
        type Counts = (usize, usize, usize, usize);
        // Every seed changes the golden case or what the judge recorded.
        type Seed = fn(&mut SearchCase, &mut Vec<Vec<u8>>) -> (Seeded, Counts);
        let (line, recorded_payloads) = searched();
        let cases: Vec<(&str, Seed)> = vec![
            ("a changed byte of the payload", |case, _| {
                let payloads = case.payloads.len();
                let (key, at) = first_string_value(&case.payloads[0]);
                let path = format!("payloads[0] (byte {at}, /{key})");
                let (changed, shown_changed, shown_committed) = byte_changed(&case.payloads[0], at);
                case.payloads[0] = changed;
                (
                    recorded(&case.case_id, path, shown_changed, shown_committed).into(),
                    (payloads, payloads - 1, payloads, 1),
                )
            }),
            ("a changed payload digest", |case, _| {
                let payloads = case.payloads.len();
                let golden = case.payloads_sha256[0].clone();
                let changed = format!(
                    "{}{}",
                    &golden[..63],
                    if golden.ends_with('0') { "1" } else { "0" }
                );
                case.payloads_sha256[0] = changed.clone();
                (
                    recorded(&case.case_id, "payloads_sha256[0]", changed, golden).into(),
                    (payloads, payloads, payloads - 1, 1),
                )
            }),
            ("a missing payload", |case, _| {
                let payloads = case.payloads.len();
                case.payloads_sha256.pop();
                case.payloads.pop();
                (
                    recorded(
                        &case.case_id,
                        "payloads.len",
                        (payloads - 1).to_string(),
                        payloads.to_string(),
                    )
                    .into(),
                    (payloads - 1, 0, 0, 1),
                )
            }),
            ("an unexpected extra payload", |case, _| {
                let payloads = case.payloads.len();
                case.payloads.push(case.payloads[0].clone());
                case.payloads_sha256.push(case.payloads_sha256[0].clone());
                (
                    recorded(
                        &case.case_id,
                        "payloads.len",
                        (payloads + 1).to_string(),
                        payloads.to_string(),
                    )
                    .into(),
                    (payloads, payloads, payloads, 1),
                )
            }),
            (
                "a changed byte of a recorded payload",
                |case, recorded_payloads| {
                    let payloads = case.payloads.len();
                    let committed = String::from_utf8_lossy(&recorded_payloads[0]).into_owned();
                    let (key, at) = first_string_value(&committed);
                    let path = format!("payloads[0] (byte {at}, /{key})");
                    let (changed, shown_changed, shown_committed) = byte_changed(&committed, at);
                    // The journal digest covers `[endpoint, payload]`.
                    let endpoint = serde_json::to_string(&case.endpoint).expect("the endpoint");
                    let digest = sha256_hex(format!("[{endpoint},{changed}]").as_bytes());
                    recorded_payloads[0] = changed.into_bytes();
                    (
                        vec![
                            recorded(&case.case_id, path, shown_committed, shown_changed),
                            recorded(
                                &case.case_id,
                                "payloads_sha256[0]",
                                &case.payloads_sha256[0],
                                digest,
                            ),
                        ]
                        .into(),
                        (payloads, payloads - 1, payloads - 1, 2),
                    )
                },
            ),
        ];
        let compared = |case: &SearchCase, recorded: &[Vec<u8>]| {
            let mut failures = Vec::new();
            let counts = compare_payloads(case, recorded, &mut failures);
            (failures, counts)
        };
        let committed: SearchCase = serde_json::from_str(&line).expect("a search case");
        let (failures, counts) = compared(&committed, &recorded_payloads);
        assert_failures(&failures, &[], "the unperturbed record");
        let payloads = committed.payloads.len();
        assert_eq!(counts, (payloads, payloads, payloads, 0));
        for (name, seed) in cases {
            let mut case: SearchCase = serde_json::from_str(&line).expect("a search case");
            let mut recorded = recorded_payloads.clone();
            let (wanted, counts_wanted) = seed(&mut case, &mut recorded);
            let (failures, counts) = compared(&case, &recorded);
            assert_failures(&failures, &wanted.failures, name);
            assert_eq!(counts, counts_wanted, "{name}: counts");
        }
    }

    /// The large-round case (audit finding 009): the reference's own search
    /// sends two requests in one judge round, and the port sends the same two.
    /// Pinned on the committed golden's case and on what `OracleJudge`
    /// receives for it on the committed C3 index.
    #[test]
    fn the_large_round_case_sends_two_requests_in_one_round() {
        let options = committed_options(tempfile::tempdir().expect("temp dir").path());
        let spec = committed_manifest().search.expect("the search section");
        let cases = read_search_cases(&options, &spec).expect("the search cases");
        let rounds = |case: &SearchCase| {
            case.trace
                .as_array()
                .into_iter()
                .flatten()
                .filter(|entry| entry["stage"] == "jev")
                .count()
        };
        let splitting: Vec<&SearchCase> = cases
            .iter()
            .filter(|case| case.payloads.len() > rounds(case))
            .collect();
        assert_eq!(
            splitting.len(),
            1,
            "the golden holds {} cases with more payloads than judge rounds: {:?}",
            splitting.len(),
            splitting
                .iter()
                .map(|case| &case.case_id)
                .collect::<Vec<_>>()
        );
        let case = splitting[0];
        let rounds = rounds(case);
        assert_eq!(case.jev_usage["requests"].as_u64(), Some(rounds as u64 + 1));

        let (_directory, index) = opened(&case.fixture);
        let judge = sag2::BatchedJudge::new(sag2::OracleJudge::new());
        sag2::search(&index, &judge, &case.query, &search_options(case)).expect("search");
        let sent = judge.transport().payloads();
        assert_eq!(sent.len(), case.payloads.len(), "{}", case.case_id);
        // Every batch of a round carries the round's state: one state per round.
        let states: BTreeSet<String> = sent
            .iter()
            .map(|payload| {
                let value: serde_json::Value = serde_json::from_slice(payload).expect("a payload");
                value["state"].as_str().expect("the state").to_owned()
            })
            .collect();
        assert_eq!(states.len(), rounds, "{}", case.case_id);
    }
}
