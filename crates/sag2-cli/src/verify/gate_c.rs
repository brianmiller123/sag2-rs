//! Gate C (search, design §1.3).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use sag2_index::{CorpusIndex, Profile};
use serde::Deserialize;

use super::preflight::{preflight, verify_manifest_files, SQLITE_ALLOWLIST};
use super::report::{failures_empty, push_gate_failure, write_report, Failure, GateFailures};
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
            let mut input = String::from("[");
            input.push_str(&sag2_json::compact_json(&sag2_json::Value::Str(
                case.endpoint.clone(),
            )));
            input.push(',');
            input.push_str(&String::from_utf8_lossy(actual));
            input.push(']');
            let digest = sha256_hex(input.as_bytes());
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

    let selected: Vec<&SearchCase> = match &options.fixtures {
        None => cases.iter().collect(),
        Some(fixtures) => {
            for fixture in fixtures {
                if !matches!(fixture.as_str(), "search" | "C0" | "C3" | "C4")
                    && !fixture.starts_with("w")
                {
                    return Err(format!(
                        "gate C fixture {fixture} is not implemented; the search section \
                         covers C0, C3 and C4"
                    ));
                }
            }
            cases
                .iter()
                .filter(|case| {
                    fixtures.iter().any(|fixture| {
                        fixture == "search"
                            || fixture == &case.fixture
                            || fixture == &format!("w{}", case.index_workers)
                    })
                })
                .collect()
        }
    };
    let selected: Vec<&SearchCase> = match &options.filter {
        None => selected,
        Some(filter) => selected
            .into_iter()
            .filter(|case| case.case_id.contains(filter.as_str()))
            .collect(),
    };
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
                dictionary_dir: None,
                rebuild: sag2_index::RebuildPolicy::Always,
                force: false,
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
    for case in &selected {
        let index = indexes
            .get(&(case.fixture.clone(), case.index_workers))
            .ok_or_else(|| format!("{}: its index was not built", case.case_id))?;
        let judge = sag2::BatchedJudge::new(sag2::OracleJudge::new());
        let options = sag2::SearchOptions {
            candidate_k: case.options.candidate_k,
            seed_k: case.options.seed_k,
            max_hops: case.options.max_hops,
            expansion_term_limit: case.options.expansion_term_limit,
            context: case.context.as_ref().map(search_context),
            query_mode: sag2::QueryMode::Lexical,
        };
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
        let expected = serde_json::json!({
            "ranked_ids": case.ranked_ids,
            "ranked_scores_bits": case.ranked_scores_bits,
            "baseline_ids": case.baseline_ids,
            "ranked_candidates": case.ranked_candidates,
            "trace": case.trace,
            "jev_usage": case.jev_usage,
            "algorithm": case.algorithm,
        });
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
    for failure in failures.iter().take(10) {
        println!(
            "  {} {}: expected {}, got {}",
            failure.case_id, failure.path, failure.expected, failure.actual
        );
    }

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
        "gates": {"C": {
            "cases": selected.len(),
            "passed": passed,
            "failed": selected.len() - passed,
            "payloads": payloads_compared,
            "payload_bytes_equal": payloads_equal,
            "payload_digests_equal": digests_equal,
            "subchecks": {
                "c1_payloads": {"cases": selected.len(), "passed": c1_passed},
                "c2_result": {"cases": selected.len(), "passed": c2_passed},
            },
            "fixtures": per_fixture.iter().map(|(fixture, (total, passed))| {
                serde_json::json!({"fixture": fixture, "cases": total, "passed": passed})
            }).collect::<Vec<_>>(),
            "index_workers": indexes.keys().map(|(fixture, workers)| {
                serde_json::json!({"fixture": fixture, "index_workers": workers})
            }).collect::<Vec<_>>(),
        }},
        "excluded_fields": ["elapsed_ms"],
        "excluded_checks": ["db_physical_bytes"],
        "failures": failures,
        "ulp_flips": [],
        "unsupported": [],
    });
    write_report(&options.report, &report);

    Ok(if failures_empty(&report) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::support::{
        assert_failures, committed_manifest, committed_options, recorded, Seeded,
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
                dictionary_dir: None,
                rebuild: sag2_index::RebuildPolicy::Always,
                force: false,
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
}
