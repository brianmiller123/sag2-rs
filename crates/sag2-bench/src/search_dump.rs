//! The `search-dump` subcommand: the judge-loop surface, with a shared judge.
//!
//! `sag2-cli search` prints a user-facing table and no trace; the judge-loop
//! differential needs the exact ids, order and `f64` bits the full search loop
//! produced, so this development tool prints them instead.  `sag2-cli` output
//! is untouched.
//!
//! The judge is [`ParityJudge`], the Rust half of a shared deterministic
//! function (`tools/differential/judge_reference.py` is the Python half):
//!
//! ```text
//! jev_score = (sum(utf8(title + "\n" + content)) % 997) / 997.0
//! jev_model = "parity-stub"
//! ```
//!
//! The byte sum is an integer and `s % 997` is exactly representable in
//! `f64`, so IEEE-754 division makes the two sides bit-identical.  The score
//! depends only on the chunk's own text, so it cannot mask an ordering
//! difference: two candidates with the same bytes tie, and every other pair is
//! ordered by content.
//!
//! Output is TSV: `#` metadata, then one row per `(query, item)`:
//!
//! | item | fields |
//! |---|---|
//! | `baseline` | rank (0-based), chunk id, document id |
//! | `candidate` | rank, chunk id, document id, hop, `jev_score`, `fusion_score`, `previous_jev_score` |
//! | `trace.retrieval` | position in the trace, the [`RetrievalTrace`] as compact JSON |
//! | `trace.judge` | position in the trace, the [`JudgeTrace`] as compact JSON |
//! | `usage` | requests, judgments, input_tokens, output_tokens, batch count |
//! | `algorithm` | the result's `algorithm` |
//! | `error` | error class, detail |
//!
//! Floats use `{:?}`, the shortest round-trip representation, and `null` marks
//! an absent `previous_jev_score`.  A trace record is serialised with
//! [`sag2_json::compact_json`], whose bytes are `json.dumps`'s
//! (`ensure_ascii=False`, `(",", ":")`), so the reference driver's
//! `json.dumps` of the same record is byte-comparable.
//!
//! Two record fields are deliberately *not* emitted with the port's full type:
//!
//! * `RetrievalTrace::term_scores` — the reference's `expansion_terms` record
//!   has no `idf` key (`sag2.py:647-660`), while [`ExpansionTerm`] stores it so
//!   a differential can compare the factor the scoring used.  The dump emits
//!   the reference's key set; Q-1 compares `idf` at the retrieval stage.
//! * `JudgeTrace` has no `stage` field, because the variant already names it;
//!   the emitted JSON carries the reference's `"stage": "jev"`.
//!
//! `# corpus_fingerprint` is the first field of the index's
//! `metadata.signature` (`["<sha256>",…]`, `signature.rs`).  The harness
//! asserts it equals the reference index's fingerprint before comparing, so a
//! dump can never describe a different corpus than the one it was built from.

use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

use sag2_json::{compact_json, Object, Value};

use sag2::{
    open_recorded, search, BatchDetail, Candidate, CorpusIndex, ExpansionQuery, ExpansionTerm,
    Judge, JudgeError, JudgeTrace, QueryMode, QueryOptions, RetrievalTrace, RoundUsage,
    SearchContext, SearchError, SearchOptions, TraceEntry, Usage,
};

use crate::dump::{emit, expansion_class, float, io_text, query_class};
use crate::metrics::parse_queries;
use crate::{set_once, value, Failure};

/// The model name stamped on the shared judge's candidates.
pub(crate) const JUDGE_MODEL: &str = "parity-stub";

/// The `search-dump` usage text.
const SEARCH_DUMP_USAGE: &str =
    "sag2-bench search-dump --index <path> --queries <tsv> --judge parity [options]\n\n\
Emits TSV: `#` metadata, then one row per (query, item): `baseline`,\n\
`candidate`, `trace.retrieval`, `trace.judge`, `usage`, `algorithm` or `error`.\n\
The items and columns are documented in search_dump.rs.  Floats are written\n\
with full precision (`{:?}`) and trace records as compact JSON.\n\n\
options:\n  \
--index <path>                 existing index (from `build --keep` or `sag2-cli build`)\n  \
--queries <tsv>                query set (`qid<TAB>query`, `#` comments skipped)\n  \
--judge parity                 the shared deterministic judge (required)\n  \
--max-hops <n>                 expansion rounds, 0..=2 (default 2)\n  \
--candidate-k <n>              candidates per round and in the result (default 100)\n  \
--seed-k <n>                   frontier seeds carried into the next hop (default 10)\n  \
--expansion-term-limit <n>     expansion terms requested per hop (default 20)\n\n\
The judge scores every candidate as (sum of the UTF-8 bytes of title + \"\\n\" +\n\
content, modulo 997) / 997.0 and stamps `jev_model = \"parity-stub\"`; it makes\n\
no model call, so usage token totals are zero and its batch list is empty.\n\
`--judge` is required: no other judge is comparable yet.";

/// A parsed `search-dump` command line.
#[derive(Debug)]
struct Config {
    index: PathBuf,
    queries: PathBuf,
    max_hops: u8,
    candidate_k: usize,
    seed_k: usize,
    expansion_term_limit: usize,
}

/// The outcome of parsing `search-dump` arguments.
enum Parsed {
    /// `--help` was given.
    Help,
    /// Run with this configuration.
    Dump(Config),
}

/// The shared deterministic judge (`score` only, like the Python half).
pub(crate) struct ParityJudge;

impl Judge for ParityJudge {
    fn score(
        &self,
        _query: &str,
        candidates: &[Candidate],
        _evidence: &[Candidate],
        _context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        let mut scored = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let total: u64 = candidate
                .hit
                .title
                .bytes()
                .chain(std::iter::once(b'\n'))
                .chain(candidate.hit.content.bytes())
                .map(u64::from)
                .sum();
            let mut candidate = candidate.clone();
            candidate.jev_score = (total % 997) as f64 / 997.0;
            candidate.jev_model = Some(JUDGE_MODEL.to_owned());
            scored.push(candidate);
        }
        Ok((
            scored,
            RoundUsage {
                requests: 1,
                judgments: candidates.len(),
                ..RoundUsage::default()
            },
        ))
    }
}

/// Run the `search-dump` subcommand.
pub(crate) fn run(args: &[String]) -> Result<(), Failure> {
    match parse(args).map_err(Failure::Usage)? {
        Parsed::Help => {
            println!("{SEARCH_DUMP_USAGE}");
            Ok(())
        }
        Parsed::Dump(config) => execute(&config).map_err(Failure::Runtime),
    }
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut index: Option<PathBuf> = None;
    let mut queries: Option<PathBuf> = None;
    let mut judge: Option<String> = None;
    let mut max_hops: Option<u8> = None;
    let mut candidate_k: Option<usize> = None;
    let mut seed_k: Option<usize> = None;
    let mut expansion_term_limit: Option<usize> = None;
    let mut position = 0;
    while position < args.len() {
        match args[position].as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--index" => {
                let path = PathBuf::from(value(args, &mut position, "--index", SEARCH_DUMP_USAGE)?);
                set_once(&mut index, "--index", SEARCH_DUMP_USAGE, path)?;
            }
            "--queries" => {
                let path =
                    PathBuf::from(value(args, &mut position, "--queries", SEARCH_DUMP_USAGE)?);
                set_once(&mut queries, "--queries", SEARCH_DUMP_USAGE, path)?;
            }
            "--judge" => {
                let name = value(args, &mut position, "--judge", SEARCH_DUMP_USAGE)?;
                if name != "parity" {
                    return Err(format!(
                        "--judge {name:?} is not available; the only judge is `parity`"
                    ));
                }
                set_once(&mut judge, "--judge", SEARCH_DUMP_USAGE, name.to_owned())?;
            }
            "--max-hops" => {
                let text = value(args, &mut position, "--max-hops", SEARCH_DUMP_USAGE)?;
                let parsed: u8 = text
                    .parse()
                    .map_err(|_| format!("--max-hops: {text:?} is not an integer"))?;
                if parsed > 2 {
                    return Err("--max-hops must be 0, 1 or 2".to_owned());
                }
                set_once(&mut max_hops, "--max-hops", SEARCH_DUMP_USAGE, parsed)?;
            }
            "--candidate-k" => {
                let text = value(args, &mut position, "--candidate-k", SEARCH_DUMP_USAGE)?;
                let parsed: usize = text
                    .parse()
                    .map_err(|_| format!("--candidate-k: {text:?} is not a positive integer"))?;
                if parsed == 0 {
                    return Err("--candidate-k must be at least 1".to_owned());
                }
                set_once(&mut candidate_k, "--candidate-k", SEARCH_DUMP_USAGE, parsed)?;
            }
            "--seed-k" => {
                let text = value(args, &mut position, "--seed-k", SEARCH_DUMP_USAGE)?;
                let parsed: usize = text
                    .parse()
                    .map_err(|_| format!("--seed-k: {text:?} is not an integer"))?;
                set_once(&mut seed_k, "--seed-k", SEARCH_DUMP_USAGE, parsed)?;
            }
            "--expansion-term-limit" => {
                let text = value(
                    args,
                    &mut position,
                    "--expansion-term-limit",
                    SEARCH_DUMP_USAGE,
                )?;
                let parsed: usize = text.parse().map_err(|_| {
                    format!("--expansion-term-limit: {text:?} is not a positive integer")
                })?;
                if parsed == 0 {
                    return Err("--expansion-term-limit must be at least 1".to_owned());
                }
                set_once(
                    &mut expansion_term_limit,
                    "--expansion-term-limit",
                    SEARCH_DUMP_USAGE,
                    parsed,
                )?;
            }
            flag => return Err(format!("unknown argument {flag}\n{SEARCH_DUMP_USAGE}")),
        }
        position += 1;
    }
    if judge.is_none() {
        return Err(format!("--judge is required\n{SEARCH_DUMP_USAGE}"));
    }
    Ok(Parsed::Dump(Config {
        index: index.ok_or_else(|| format!("--index is required\n{SEARCH_DUMP_USAGE}"))?,
        queries: queries.ok_or_else(|| format!("--queries is required\n{SEARCH_DUMP_USAGE}"))?,
        max_hops: max_hops.unwrap_or(sag2::DEFAULT_MAX_HOPS),
        candidate_k: candidate_k.unwrap_or(sag2::DEFAULT_CANDIDATE_K),
        seed_k: seed_k.unwrap_or(sag2::DEFAULT_SEED_K),
        expansion_term_limit: expansion_term_limit.unwrap_or(sag2::DEFAULT_EXPANSION_TERM_LIMIT),
    }))
}

fn execute(config: &Config) -> Result<(), String> {
    let text = fs::read_to_string(&config.queries).map_err(|error| {
        format!(
            "cannot read queries file {}: {error}",
            config.queries.display()
        )
    })?;
    let rows = parse_queries(&text, true)
        .map_err(|error| format!("{}: {error}", config.queries.display()))?;
    // One reader: the dump is a single-threaded observation, and the ranking
    // and statistics caches are shared across readers anyway.
    let index = open_recorded(
        &config.index,
        None,
        QueryOptions {
            workers: 1,
            ..QueryOptions::default()
        },
    )
    .map_err(|error| format!("cannot open {}: {error}", config.index.display()))?;
    let fingerprint = corpus_fingerprint(index.signature())?;

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    header(&mut out, config, fingerprint)
        .map_err(|error| format!("cannot write the dump: {error}"))?;
    for row in &rows {
        dump_query(&index, &mut out, config, &row.qid, &row.query)
            .map_err(|error| format!("{}: {error}", row.qid))?;
    }
    out.flush()
        .map_err(|error| format!("cannot write the dump: {error}"))
}

/// The corpus fingerprint `metadata.signature` certifies (`signature.rs`).
///
/// A signature is `[<fingerprint>, <chunk_chars>, <schema>, <source_dir|null>,
/// <chunk_policy>, …]`; the port writes it and the reference writes the same
/// shape (`sag2.py:211-220`), so the first JSON string is the corpus sha256.
fn corpus_fingerprint(signature: &str) -> Result<&str, String> {
    let malformed =
        || format!("the index signature {signature:?} does not start with a corpus fingerprint");
    let rest = signature.strip_prefix("[\"").ok_or_else(malformed)?;
    let end = rest.find('"').ok_or_else(malformed)?;
    Ok(&rest[..end])
}

fn header(out: &mut impl Write, config: &Config, fingerprint: &str) -> io::Result<()> {
    writeln!(out, "# sag2-bench search-dump")?;
    writeln!(
        out,
        "# index {}",
        crate::dump::escape(&config.index.display().to_string())
    )?;
    writeln!(
        out,
        "# queries {}",
        crate::dump::escape(&config.queries.display().to_string())
    )?;
    writeln!(out, "# judge parity")?;
    writeln!(out, "# corpus_fingerprint {fingerprint}")?;
    writeln!(out, "# max_hops {}", config.max_hops)?;
    writeln!(out, "# candidate_k {}", config.candidate_k)?;
    writeln!(out, "# seed_k {}", config.seed_k)?;
    writeln!(
        out,
        "# expansion_term_limit {}",
        config.expansion_term_limit
    )?;
    writeln!(out, "# columns qid<TAB>item<TAB>fields...")?;
    Ok(())
}

/// One query's search loop and trace, under the shared judge.
fn dump_query(
    index: &CorpusIndex,
    out: &mut impl Write,
    config: &Config,
    qid: &str,
    query: &str,
) -> Result<(), String> {
    let options = SearchOptions {
        candidate_k: config.candidate_k,
        seed_k: config.seed_k,
        max_hops: config.max_hops,
        expansion_term_limit: config.expansion_term_limit,
        context: None,
        query_mode: QueryMode::Lexical,
    };
    let result = match search(index, &ParityJudge, query, &options) {
        Ok(result) => result,
        Err(error) => {
            emit(
                out,
                qid,
                "error",
                &[search_class(&error).to_owned(), error.to_string()],
            )
            .map_err(io_text)?;
            return Ok(());
        }
    };
    for (rank, candidate) in result.baseline.iter().enumerate() {
        emit(
            out,
            qid,
            "baseline",
            &[
                rank.to_string(),
                candidate.hit.id.to_string(),
                candidate.hit.document_id.to_string(),
            ],
        )
        .map_err(io_text)?;
    }
    for (rank, candidate) in result.candidates.iter().enumerate() {
        emit(
            out,
            qid,
            "candidate",
            &[
                rank.to_string(),
                candidate.hit.id.to_string(),
                candidate.hit.document_id.to_string(),
                candidate.hop.to_string(),
                float(candidate.jev_score),
                float(candidate.fusion_score),
                match candidate.previous_jev_score {
                    Some(score) => float(score),
                    None => "null".to_owned(),
                },
            ],
        )
        .map_err(io_text)?;
    }
    for (position, entry) in result.trace.iter().enumerate() {
        let (item, record) = match entry {
            TraceEntry::Retrieval(trace) => ("trace.retrieval", retrieval_json(trace)),
            TraceEntry::Judge(trace) => ("trace.judge", judge_json(trace)),
        };
        emit(out, qid, item, &[position.to_string(), record]).map_err(io_text)?;
    }
    emit(out, qid, "usage", &usage_fields(&result.usage)).map_err(io_text)?;
    emit(out, qid, "algorithm", &[result.algorithm.to_owned()]).map_err(io_text)?;
    Ok(())
}

fn usage_fields(usage: &Usage) -> Vec<String> {
    vec![
        usage.requests.to_string(),
        usage.judgments.to_string(),
        usage.input_tokens.to_string(),
        usage.output_tokens.to_string(),
        usage.batches.len().to_string(),
    ]
}

/// One `RetrievalTrace`, in the reference dict's key order (`sag2.py:969-980`).
///
/// `term_scores` omits `ExpansionTerm::idf` because the reference's
/// `expansion_terms` record never carries it; see the module docs.
fn retrieval_json(trace: &RetrievalTrace) -> String {
    let mut object = Object::new();
    object.insert("stage", Value::Str(trace.stage.to_owned()));
    object.insert("hop", Value::Int(i64::from(trace.hop)));
    object.insert("count", Value::Int(as_int(trace.count)));
    object.insert(
        "candidate_document_ids",
        Value::Array(
            trace
                .candidate_document_ids
                .iter()
                .copied()
                .map(Value::Int)
                .collect(),
        ),
    );
    object.insert(
        "candidate_ids",
        Value::Array(
            trace
                .candidate_ids
                .iter()
                .copied()
                .map(Value::Int)
                .collect(),
        ),
    );
    object.insert(
        "terms",
        Value::Array(
            trace
                .terms
                .iter()
                .map(|term| Value::Str(term.clone()))
                .collect(),
        ),
    );
    object.insert(
        "term_scores",
        Value::Array(trace.term_scores.iter().map(term_json).collect()),
    );
    object.insert(
        "expansion_queries",
        Value::Array(trace.expansion_queries.iter().map(query_json).collect()),
    );
    compact_json(&Value::Object(object))
}

/// One `term_scores` entry (`sag2.py:647-660`, then `:656`'s scored record).
fn term_json(term: &ExpansionTerm) -> Value {
    let mut object = Object::new();
    object.insert("term", Value::Str(term.term.clone()));
    object.insert("score", Value::Float(term.score));
    object.insert("unweighted_score", Value::Float(term.unweighted_score));
    object.insert("seed_weight", Value::Float(term.seed_weight));
    object.insert("seed_jev_score", Value::Float(term.seed_jev_score));
    object.insert("term_frequency", Value::Int(term.term_frequency));
    object.insert("document_frequency", Value::Int(term.document_frequency));
    object.insert(
        "query_context_score",
        Value::Float(term.query_context_score),
    );
    object.insert("seed_document_id", Value::Int(term.seed_document_id));
    object.insert("kind", Value::Str(term.kind.as_str().to_owned()));
    // The reference adds the key only for name-phrase terms (`sag2.py:659`).
    if let Some(name) = &term.name {
        object.insert("name", Value::Str(name.clone()));
    }
    Value::Object(object)
}

/// One `expansion_queries` entry (`sag2.py:723-733`).
fn query_json(query: &ExpansionQuery) -> Value {
    let mut object = Object::new();
    object.insert("term", Value::Str(query.term.clone()));
    object.insert("term_rank", Value::Int(as_int(query.term_rank)));
    object.insert("kind", Value::Str(query.kind.as_str().to_owned()));
    object.insert(
        "match_expression",
        Value::Str(query.match_expression.clone()),
    );
    object.insert(
        "ranking_expression",
        Value::Str(query.ranking_expression.clone()),
    );
    object.insert("retrieved_count", Value::Int(as_int(query.retrieved_count)));
    object.insert(
        "selected",
        Value::Array(
            query
                .selected
                .iter()
                .map(|selected| {
                    let mut entry = Object::new();
                    entry.insert("document_id", Value::Int(selected.document_id));
                    entry.insert("bm25_rank", Value::Int(as_int(selected.bm25_rank)));
                    entry.insert("bm25_score", Value::Float(selected.bm25_score));
                    Value::Object(entry)
                })
                .collect(),
        ),
    );
    Value::Object(object)
}

/// One `JudgeTrace` (`sag2.py:1014-1031`), with the variant's implicit stage.
fn judge_json(trace: &JudgeTrace) -> String {
    let mut object = Object::new();
    object.insert("stage", Value::Str("jev".to_owned()));
    object.insert("hop", Value::Int(i64::from(trace.hop)));
    object.insert("count", Value::Int(as_int(trace.count)));
    object.insert(
        "carried_seed_count",
        Value::Int(as_int(trace.carried_seed_count)),
    );
    object.insert(
        "protected_bm25_count",
        Value::Int(as_int(trace.protected_bm25_count)),
    );
    object.insert(
        "evidence_ids",
        Value::Array(trace.evidence_ids.iter().copied().map(Value::Int).collect()),
    );
    object.insert(
        "scores",
        Value::Array(
            trace
                .scores
                .iter()
                .map(|score| {
                    let mut entry = Object::new();
                    entry.insert("id", Value::Int(score.id));
                    entry.insert("score", Value::Float(score.score));
                    Value::Object(entry)
                })
                .collect(),
        ),
    );
    object.insert(
        "batches",
        Value::Array(trace.batches.iter().map(batch_json).collect()),
    );
    compact_json(&Value::Object(object))
}

/// One batch detail (`sag2.py:904-913`).
fn batch_json(detail: &BatchDetail) -> Value {
    let mut object = Object::new();
    object.insert(
        "candidate_count",
        Value::Int(as_int(detail.candidate_count)),
    );
    object.insert(
        "estimated_input_tokens",
        Value::Int(as_int(detail.estimated_input_tokens)),
    );
    object.insert(
        "request_attempts",
        Value::Int(as_int(detail.request_attempts)),
    );
    object.insert("http_attempts", Value::Int(as_int(detail.http_attempts)));
    object.insert(
        "failed_attempts",
        Value::Object(detail.failed_attempts.clone()),
    );
    object.insert("input_tokens", Value::Int(as_int(detail.input_tokens)));
    object.insert("output_tokens", Value::Int(as_int(detail.output_tokens)));
    object.insert("model", Value::Str(detail.model.clone()));
    Value::Object(object)
}

/// `usize -> i64` for the JSON writer, which carries Python ints.
fn as_int(value: usize) -> i64 {
    i64::try_from(value).expect("a search count fits in i64")
}

/// The cross-implementation class of a search-loop failure.
fn search_class(error: &SearchError) -> &'static str {
    match error {
        SearchError::Hops(_) => "hops",
        SearchError::Query(inner) => query_class(inner),
        SearchError::Expansion(inner) => expansion_class(inner),
        SearchError::Judge(JudgeError::Contract { .. }) => "judge_contract",
        SearchError::Judge(JudgeError::DataGap { .. }) => "judge_data_gap",
        SearchError::Dpp(_) => "dpp",
    }
}
