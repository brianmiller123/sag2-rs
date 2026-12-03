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
//! | `judge.pool.ids` | hop, the ordered chunk ids the judge was handed |
//! | `judge.pool.values` | hop, the `jev_score` each pooled id carried (`null` before a round scored it) |
//! | `judge.evidence.records` | hop, the evidence list as received: `id`, `title`, `jev_score`, `previous_jev_score` |
//! | `judge.payload.state` | hop, the exact `compact_json(state)` string `BatchedJudge` put in the payload (`--context` only) |
//! | `judge.payload.state_sha256` | hop, the sha256 of that string (`--context` only) |
//! | `judge.payload.questions` | hop, batch index, the batch's ordered `candidate_{id}` questions as compact JSON (`--context` only) |
//! | `judge.payload.heading` | hop, batch index, one flag per question: whether it carries `candidate_heading` (`--context` only) |
//! | `judge.payload.batch` | hop, batch index, question count (recorded, never compared: batch boundaries are a non-goal) |
//! | `usage` | requests, judgments, input_tokens, output_tokens, batch count |
//! | `algorithm` | the result's `algorithm` |
//! | `error` | error class, detail |
//!
//! The pool rows are the judge's own input, recorded inside [`ParityJudge`]:
//! `JudgeTrace::scores` is `ranked(retained)`, so without them the pool order
//! and the value a duplicate kept (`merged`/`merged_pool`) would be invisible.
//! The evidence rows likewise carry the hop-2 `previous_jev_score` attach,
//! which never reaches a final candidate.  One row set is emitted per judge
//! round, in hop order, and the dump refuses a round/trace mismatch.
//!
//! # The judge is the real payload builder
//!
//! [`ParityJudge`] delegates to `BatchedJudge<ParityTransport>`: the reference's
//! state construction, question construction and packing run for real
//! (`sag2.py:817-927`), and only the `Transport` (the reference's
//! `JevClient.request`) is replaced.  The Python half of the differential
//! (`tools/differential/judge_reference.py`) runs the real `JevClient.score`
//! with only `request` overridden, so the two sides build the payload with
//! their own production code and the observed payloads are the contract.
//!
//! `ParityTransport` answers from the question bytes with the shared
//! deterministic function
//! `(sum(utf8(candidate_title + "\n" + candidate_passage)) % 997) / 997.0`,
//! so a payload difference cannot hide behind a score difference.
//!
//! The usage accounting is the Q-2 contract (`plans/judge-loop-parity.md` §2):
//! both sides report `requests = 1`, zero input/output tokens and no batches,
//! because the transport makes no real request and token counts are not
//! comparable here.  The payload rows are the observation; they are emitted
//! only when `--context` is given, so the context-free stage keeps its Q-2
//! surface and the committed golden stays inside its byte budget.
//!
//! `--context <file.json>` supplies the multi-turn context
//! (`plans/context-parity.md` §3; `agentic_sag2.py:73-85`).  It is validated
//! strictly before the index is opened, so a malformed context is a usage error
//! (exit 2) and never a partial run.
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
//! `# corpus_fingerprint` is `CorpusIndex::corpus_fingerprint()`: the first
//! field of the index's `metadata.signature` (`["<sha256>",…]`,
//! `signature.rs`), read from that index's own signature.  The harness asserts
//! it equals the reference index's fingerprint before comparing, so a dump can
//! never describe a different corpus than the one it was built from.

use std::fs;
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use sag2_json::{compact_json, Object, Value};

use sag2::{
    open_recorded, search, Answer, BatchDetail, BatchedJudge, Candidate, CorpusIndex,
    ExpansionQuery, ExpansionTerm, FinalRanking, Judge, JudgeError, JudgeTrace, Payload, QueryMode,
    QueryOptions, Response, RetrievalTrace, RoundUsage, SearchContext, SearchError, SearchOptions,
    SearchResult, Selected, TraceEntry, TraceScore, Transport, Usage,
};

use crate::dump::{emit, expansion_class, float, io_text, query_class};
use crate::metrics::parse_queries;
use crate::{context, set_once, value, Failure};

/// The model name stamped on the shared judge's candidates.
pub(crate) const JUDGE_MODEL: &str = "parity-stub";

/// The `search-dump` usage text.
const SEARCH_DUMP_USAGE: &str =
    "sag2-bench search-dump --index <path> --queries <tsv> --judge parity [options]\n\n\
Emits TSV: `#` metadata, then one row per (query, item): `baseline`,\n\
`candidate`, `trace.retrieval`, `trace.judge`, `judge.pool.ids`,\n\
`judge.pool.values`, `judge.evidence.records`, `usage`, `algorithm` or\n\
`error`; with `--context` also `judge.payload.state`,\n\
`judge.payload.state_sha256`, `judge.payload.questions`,\n\
`judge.payload.heading` and `judge.payload.batch`.  The items and columns are\n\
documented in search_dump.rs.  Floats are written with full precision (`{:?}`)\n\
and records as compact JSON.\n\n\
options:\n  \
--index <path>                 existing index (from `build --keep` or `sag2-cli build`)\n  \
--queries <tsv>                query set (`qid<TAB>query`, `#` comments skipped)\n  \
--judge parity                 the shared deterministic judge (required)\n  \
--context <file.json>          multi-turn context (agentic_sag2.py's shape);\n                                 \
validated before the index is opened\n  \
--max-hops <n>                 expansion rounds, 0..=2 (default 2)\n  \
--candidate-k <n>              candidates per round and in the result (default 100)\n  \
--seed-k <n>                   frontier seeds carried into the next hop (default 10)\n  \
--expansion-term-limit <n>     expansion terms requested per hop (default 20)\n  \
--source-dir <dir>             source tree of a contentless `source_dir` index;\n                                 \
a materialised index ignores it\n\n\
The judge is the real payload builder (`BatchedJudge`) over a recording\n\
transport; it scores every candidate as (sum of the UTF-8 bytes of title +\n\
\"\\n\" + content, modulo 997) / 997.0 and stamps `jev_model = \"parity-stub\"`.\n\
It makes no model call, so usage token totals are zero and its batch list is\n\
empty (the Q-2 accounting).  `--judge` is required: no other judge is\n\
comparable yet.";

/// A parsed `search-dump` command line.
#[derive(Debug)]
struct Config {
    index: PathBuf,
    queries: PathBuf,
    context: Option<PathBuf>,
    max_hops: u8,
    candidate_k: usize,
    seed_k: usize,
    expansion_term_limit: usize,
    /// Source tree of a contentless index (`--source-dir`); `None` unchanged.
    source_dir: Option<PathBuf>,
}

/// The outcome of parsing `search-dump` arguments.
enum Parsed {
    /// `--help` was given.
    Help,
    /// Run with this configuration.
    Dump(Config),
}

/// One evidence entry exactly as the judge received it.
///
/// `jev_score` is `Some` only for an entry a previous round scored; the
/// reference marks the same thing by the presence of its `jev_score` key.
/// `previous_jev_score` is the hop-2 attach (`search.rs:496`), which never
/// reaches a final candidate and is otherwise unobservable.
#[derive(Debug)]
struct EvidenceRecord {
    id: i64,
    title: String,
    jev_score: Option<f64>,
    previous_jev_score: Option<f64>,
}

/// One round exactly as the judge received it.
///
/// `pool_values` is the value each pooled id carried at hand-over — its
/// `jev_score`, or `None` when no round had scored it yet — so a duplicate
/// resolved to the carried (scored) object in `merged_pool` is distinguishable
/// from one resolved to the raw `protected` object.
#[derive(Debug)]
struct RoundObservation {
    pool_ids: Vec<i64>,
    pool_values: Vec<Option<f64>>,
    evidence: Vec<EvidenceRecord>,
    /// The slice of the transport log this round sent, in request order.
    payloads: Range<usize>,
}

/// One request the real payload builder sent (`sag2.py:882-884`).
#[derive(Debug, Clone)]
struct PayloadRecord {
    model: String,
    state: String,
    questions: Vec<(String, Value)>,
}

/// The transport of the shared judge: record every payload, answer from its
/// bytes.
///
/// The answer is the shared deterministic score
/// `(sum(utf8(title + "\n" + passage)) % 997) / 997.0`, computed from the
/// payload's own question instructions so a score difference cannot mask a
/// payload difference.  It is the Rust half of
/// `tools/differential/judge_reference.py`'s stub `request`.
struct ParityTransport {
    payloads: Mutex<Vec<PayloadRecord>>,
}

impl ParityTransport {
    fn new() -> Self {
        ParityTransport {
            payloads: Mutex::new(Vec::new()),
        }
    }

    fn log(&self) -> MutexGuard<'_, Vec<PayloadRecord>> {
        self.payloads.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The payloads sent so far, in request order.
    fn snapshot(&self) -> Vec<PayloadRecord> {
        self.log().clone()
    }
}

impl Transport for ParityTransport {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        self.log().push(PayloadRecord {
            model: payload.model.clone(),
            state: payload.state.clone(),
            questions: payload.questions.clone(),
        });
        let mut answers = Vec::with_capacity(payload.questions.len());
        for (key, question) in &payload.questions {
            let (title, passage) =
                candidate_text(question).ok_or_else(|| JudgeError::Contract {
                    detail: format!("question {key} carries no candidate_title/candidate_passage"),
                })?;
            answers.push((
                key.clone(),
                Answer {
                    question_type: "noul".to_owned(),
                    noul: parity_score(title, passage),
                },
            ));
        }
        Ok(Response {
            model: JUDGE_MODEL.to_owned(),
            answers,
            // The Q-2 usage contract: no real request, so no token accounting.
            input_tokens: 0,
            output_tokens: 0,
            request_attempts: 1,
            http_attempts: None,
            failed_attempts: Object::new(),
        })
    }
}

/// The shared deterministic score, byte-identical to the Python half.
fn parity_score(title: &str, passage: &str) -> f64 {
    let total: u64 = title
        .bytes()
        .chain(std::iter::once(b'\n'))
        .chain(passage.bytes())
        .map(u64::from)
        .sum();
    (total % 997) as f64 / 997.0
}

/// A built question's `candidate_title` and `candidate_passage`.
fn candidate_text(question: &Value) -> Option<(&str, &str)> {
    let Value::Object(object) = question else {
        return None;
    };
    let Value::Object(instructions) = object.get("instructions")? else {
        return None;
    };
    match (
        instructions.get("candidate_title"),
        instructions.get("candidate_passage"),
    ) {
        (Some(Value::Str(title)), Some(Value::Str(passage))) => Some((title, passage)),
        _ => None,
    }
}

/// Whether a built question carries `candidate_heading` (`sag2.py:865-866`).
fn question_has_heading(question: &Value) -> bool {
    let Value::Object(object) = question else {
        return false;
    };
    let Some(Value::Object(instructions)) = object.get("instructions") else {
        return false;
    };
    instructions.get("candidate_heading").is_some()
}

/// The shared judge: the real [`BatchedJudge`] plus its input observation.
///
/// The pool and evidence are recorded before the builder consumes them (the
/// trace only carries `ranked(retained)`, not the pool), then
/// [`BatchedJudge::score_owned`] runs unchanged: the state, every question and
/// the packing are the production code path.  Only [`Transport`] is replaced.
///
/// One instance serves a whole `search-dump` run: `BatchedJudge::new` parses
/// the embedded o200k BPE asset, so rebuilding it per query would add that
/// parse to every row.  [`ParityJudge::reset`] clears the observation between
/// queries.
pub(crate) struct ParityJudge {
    rounds: Mutex<Vec<RoundObservation>>,
    inner: BatchedJudge<ParityTransport>,
}

impl ParityJudge {
    fn new() -> Self {
        ParityJudge {
            rounds: Mutex::new(Vec::new()),
            inner: BatchedJudge::new(ParityTransport::new()),
        }
    }

    /// Forget the previous query's rounds and payload log.
    fn reset(&self) {
        self.rounds().clear();
        self.inner.transport().log().clear();
    }

    /// The rounds scored so far, in call order (one call per hop).
    fn rounds(&self) -> MutexGuard<'_, Vec<RoundObservation>> {
        self.rounds.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Every payload the judge sent, in request order.
    fn payloads(&self) -> Vec<PayloadRecord> {
        self.inner.transport().snapshot()
    }
}

impl Judge for ParityJudge {
    fn score(
        &self,
        query: &str,
        candidates: &[Candidate],
        evidence: &[Candidate],
        context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        self.score_owned(query, candidates.to_vec(), evidence, context)
    }

    fn score_owned(
        &self,
        query: &str,
        candidates: Vec<Candidate>,
        evidence: &[Candidate],
        context: Option<&SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        let observation = RoundObservation {
            pool_ids: candidates
                .iter()
                .map(|candidate| candidate.hit.id)
                .collect(),
            pool_values: candidates
                .iter()
                .map(|candidate| candidate.jev_model.is_some().then_some(candidate.jev_score))
                .collect(),
            evidence: evidence
                .iter()
                .map(|candidate| EvidenceRecord {
                    id: candidate.hit.id,
                    title: candidate.hit.title.clone(),
                    jev_score: candidate.jev_model.is_some().then_some(candidate.jev_score),
                    previous_jev_score: candidate.previous_jev_score,
                })
                .collect(),
            payloads: 0..0,
        };
        let start = self.inner.transport().log().len();
        let (scored, usage) = self
            .inner
            .score_owned(query, candidates, evidence, context)?;
        let end = self.inner.transport().log().len();
        self.rounds().push(RoundObservation {
            payloads: start..end,
            ..observation
        });
        // The Q-2 accounting (`plans/judge-loop-parity.md` §2): both sides
        // report one request, the scored count, zero tokens and no batches.
        // The real packing still runs; the batch boundaries are a non-goal and
        // the reference's stub encoding makes them incomparable.
        Ok((
            scored,
            RoundUsage {
                requests: 1,
                judgments: usage.judgments,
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
        Parsed::Dump(config) => {
            // Read and validate the context before the index is opened: a
            // malformed context is a usage error, not a partial run.
            let context = match config.context.as_deref() {
                Some(path) => Some(context::load(path).map_err(Failure::Usage)?),
                None => None,
            };
            execute(&config, context.as_ref()).map_err(Failure::Runtime)
        }
    }
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut index: Option<PathBuf> = None;
    let mut queries: Option<PathBuf> = None;
    let mut context: Option<PathBuf> = None;
    let mut judge: Option<String> = None;
    let mut max_hops: Option<u8> = None;
    let mut candidate_k: Option<usize> = None;
    let mut seed_k: Option<usize> = None;
    let mut expansion_term_limit: Option<usize> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut position = 0;
    while position < args.len() {
        match args[position].as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--source-dir" => {
                let path = PathBuf::from(value(
                    args,
                    &mut position,
                    "--source-dir",
                    SEARCH_DUMP_USAGE,
                )?);
                set_once(&mut source_dir, "--source-dir", SEARCH_DUMP_USAGE, path)?;
            }
            "--index" => {
                let path = PathBuf::from(value(args, &mut position, "--index", SEARCH_DUMP_USAGE)?);
                set_once(&mut index, "--index", SEARCH_DUMP_USAGE, path)?;
            }
            "--queries" => {
                let path =
                    PathBuf::from(value(args, &mut position, "--queries", SEARCH_DUMP_USAGE)?);
                set_once(&mut queries, "--queries", SEARCH_DUMP_USAGE, path)?;
            }
            "--context" => {
                let path =
                    PathBuf::from(value(args, &mut position, "--context", SEARCH_DUMP_USAGE)?);
                set_once(&mut context, "--context", SEARCH_DUMP_USAGE, path)?;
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
                // SQLite takes a signed 64-bit LIMIT; above `i64::MAX` it
                // wraps negative (unbounded), so reject the value at parse
                // time like the sibling `query` and `dump` parsers.
                if parsed > i64::MAX as usize {
                    return Err(format!(
                        "--candidate-k must be at most {} (SQLite's LIMIT is a signed 64-bit integer)",
                        i64::MAX
                    ));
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
        context,
        max_hops: max_hops.unwrap_or(sag2::DEFAULT_MAX_HOPS),
        candidate_k: candidate_k.unwrap_or(sag2::DEFAULT_CANDIDATE_K),
        seed_k: seed_k.unwrap_or(sag2::DEFAULT_SEED_K),
        expansion_term_limit: expansion_term_limit.unwrap_or(sag2::DEFAULT_EXPANSION_TERM_LIMIT),
        source_dir,
    }))
}

fn execute(config: &Config, context: Option<&SearchContext>) -> Result<(), String> {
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
            source_dir: config.source_dir.clone(),
            ..QueryOptions::default()
        },
    )
    .map_err(|error| format!("cannot open {}: {error}", config.index.display()))?;
    let fingerprint = index.corpus_fingerprint().ok_or_else(|| {
        format!(
            "the index signature {:?} does not start with a corpus fingerprint",
            index.signature()
        )
    })?;

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    header(&mut out, config, &fingerprint)
        .map_err(|error| format!("cannot write the dump: {error}"))?;
    // One judge (one tokenizer parse) for the whole run; its observation is
    // reset per query.
    let judge = ParityJudge::new();
    for row in &rows {
        dump_query(
            &index, &mut out, config, context, &judge, &row.qid, &row.query,
        )
        .map_err(|error| format!("{}: {error}", row.qid))?;
    }
    out.flush()
        .map_err(|error| format!("cannot write the dump: {error}"))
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
    writeln!(
        out,
        "# context {}",
        match &config.context {
            Some(path) => crate::dump::escape(&path.display().to_string()),
            None => "none".to_owned(),
        }
    )?;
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
///
/// The judge is passed in (one tokenizer parse per run) and its observation is
/// reset here, so this query's dump rows never carry the previous query's
/// rounds or payloads.
fn dump_query(
    index: &CorpusIndex,
    out: &mut impl Write,
    config: &Config,
    context: Option<&SearchContext>,
    judge: &ParityJudge,
    qid: &str,
    query: &str,
) -> Result<(), String> {
    let options = SearchOptions {
        candidate_k: config.candidate_k,
        seed_k: config.seed_k,
        max_hops: config.max_hops,
        expansion_term_limit: config.expansion_term_limit,
        context: context.cloned(),
        query_mode: QueryMode::Lexical,
        scope: None,
        final_ranking: FinalRanking::Dpp,
        cancel: None,
    };
    judge.reset();
    let result = match search(index, judge, query, &options) {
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
    // Every `SearchResult` field is bound: a new one is a compile error here
    // rather than a silently un-emitted observable.  `elapsed_ms` is the one
    // excluded field (it is wall clock, not part of the compared surface).
    let SearchResult {
        candidates,
        baseline,
        trace,
        usage,
        elapsed_ms: _,
        algorithm,
    } = &result;
    for (rank, candidate) in baseline.iter().enumerate() {
        let Candidate {
            hit,
            hop: _,
            fusion_score: _,
            jev_score: _,
            jev_model: _,
            previous_jev_score: _,
        } = candidate;
        emit(
            out,
            qid,
            "baseline",
            &[
                rank.to_string(),
                hit.id.to_string(),
                hit.document_id.to_string(),
            ],
        )
        .map_err(io_text)?;
    }
    for (rank, candidate) in candidates.iter().enumerate() {
        let Candidate {
            hit,
            hop,
            fusion_score,
            jev_score,
            jev_model: _,
            previous_jev_score,
        } = candidate;
        emit(
            out,
            qid,
            "candidate",
            &[
                rank.to_string(),
                hit.id.to_string(),
                hit.document_id.to_string(),
                hop.to_string(),
                float(*jev_score),
                float(*fusion_score),
                match previous_jev_score {
                    Some(score) => float(*score),
                    None => "null".to_owned(),
                },
            ],
        )
        .map_err(io_text)?;
    }
    for (position, entry) in trace.iter().enumerate() {
        let (item, record) = match entry {
            TraceEntry::Retrieval(trace) => ("trace.retrieval", retrieval_json(trace)),
            TraceEntry::Judge(trace) => ("trace.judge", judge_json(trace)),
        };
        emit(out, qid, item, &[position.to_string(), record]).map_err(io_text)?;
    }
    // The judge's own input, one row set per round.  The trace names each
    // round's hop; a mismatch means the observation cannot be attributed.
    let judge_hops: Vec<u32> = trace
        .iter()
        .filter_map(|entry| match entry {
            TraceEntry::Judge(trace) => Some(trace.hop),
            TraceEntry::Retrieval(_) => None,
        })
        .collect();
    let rounds = judge.rounds();
    if rounds.len() != judge_hops.len() {
        return Err(format!(
            "the judge scored {} round(s), but the trace holds {} judge record(s)",
            rounds.len(),
            judge_hops.len()
        ));
    }
    for (hop, round) in judge_hops.iter().zip(rounds.iter()) {
        let hop = hop.to_string();
        emit(
            out,
            qid,
            "judge.pool.ids",
            &[hop.clone(), ids_json(&round.pool_ids)],
        )
        .map_err(io_text)?;
        emit(
            out,
            qid,
            "judge.pool.values",
            &[hop.clone(), pool_values_json(&round.pool_values)],
        )
        .map_err(io_text)?;
        emit(
            out,
            qid,
            "judge.evidence.records",
            &[hop, evidence_json(&round.evidence)],
        )
        .map_err(io_text)?;
    }
    if context.is_some() {
        // One state per round; `BatchedJudge` serialises it once and reuses it
        // for every request, so a differing state inside a round is a bug in
        // the observation, not data.
        let payloads = judge.payloads();
        for (hop, round) in judge_hops.iter().zip(rounds.iter()) {
            let hop = hop.to_string();
            let batch = payloads.get(round.payloads.clone()).ok_or_else(|| {
                format!(
                    "the judge payload log lost round {hop}'s requests ({}..{})",
                    round.payloads.start, round.payloads.end
                )
            })?;
            let Some(first) = batch.first() else {
                return Err(format!(
                    "the judge scored hop {hop} but sent no request; the payload is unobservable"
                ));
            };
            if batch
                .iter()
                .any(|payload| payload.state != first.state || payload.model != first.model)
            {
                return Err(format!(
                    "hop {hop}'s requests carry different model/state values"
                ));
            }
            emit(
                out,
                qid,
                "judge.payload.state",
                &[hop.clone(), first.state.clone()],
            )
            .map_err(io_text)?;
            emit(
                out,
                qid,
                "judge.payload.state_sha256",
                &[hop.clone(), state_sha256(&first.state)],
            )
            .map_err(io_text)?;
            for (batch_index, payload) in batch.iter().enumerate() {
                let batch_index = batch_index.to_string();
                emit(
                    out,
                    qid,
                    "judge.payload.questions",
                    &[
                        hop.clone(),
                        batch_index.clone(),
                        questions_json(&payload.questions),
                    ],
                )
                .map_err(io_text)?;
                emit(
                    out,
                    qid,
                    "judge.payload.heading",
                    &[
                        hop.clone(),
                        batch_index.clone(),
                        headings_json(&payload.questions),
                    ],
                )
                .map_err(io_text)?;
                emit(
                    out,
                    qid,
                    "judge.payload.batch",
                    &[
                        hop.clone(),
                        batch_index,
                        payload.questions.len().to_string(),
                    ],
                )
                .map_err(io_text)?;
            }
        }
    }
    drop(rounds);
    emit(out, qid, "usage", &usage_fields(usage)).map_err(io_text)?;
    emit(out, qid, "algorithm", &[algorithm.to_string()]).map_err(io_text)?;
    Ok(())
}

/// One integer list, as the compact JSON the reference's lists encode.
fn ids_json(ids: &[i64]) -> String {
    compact_json(&Value::Array(ids.iter().copied().map(Value::Int).collect()))
}

/// The pool's per-id carried value (`null` for an unscored entry).
fn pool_values_json(values: &[Option<f64>]) -> String {
    compact_json(&Value::Array(
        values
            .iter()
            .map(|value| match value {
                Some(score) => Value::Float(*score),
                None => Value::Null,
            })
            .collect(),
    ))
}

/// The evidence list, with the hop-2 `previous_jev_score` payload.
fn evidence_json(records: &[EvidenceRecord]) -> String {
    compact_json(&Value::Array(
        records
            .iter()
            .map(|record| {
                let mut object = Object::new();
                object.insert("id", Value::Int(record.id));
                object.insert("title", Value::Str(record.title.clone()));
                object.insert(
                    "jev_score",
                    match record.jev_score {
                        Some(score) => Value::Float(score),
                        None => Value::Null,
                    },
                );
                object.insert(
                    "previous_jev_score",
                    match record.previous_jev_score {
                        Some(score) => Value::Float(score),
                        None => Value::Null,
                    },
                );
                Value::Object(object)
            })
            .collect(),
    ))
}

/// One request's ordered questions, as the exact compact JSON the payload holds.
///
/// The object's insertion order is the candidate order (`BatchedJudge` builds
/// `candidate_{id}` keys in pool order), so this string carries both the key
/// order and every question's exact bytes.
fn questions_json(questions: &[(String, Value)]) -> String {
    let mut object = Object::with_capacity(questions.len());
    for (key, value) in questions {
        object.insert(key.clone(), value.clone());
    }
    compact_json(&Value::Object(object))
}

/// One request's `candidate_heading` presence, one flag per question.
///
/// A separate item from `judge.payload.questions` so a heading regression names
/// the field instead of only a byte offset.
fn headings_json(questions: &[(String, Value)]) -> String {
    compact_json(&Value::Array(
        questions
            .iter()
            .map(|(_, question)| Value::Bool(question_has_heading(question)))
            .collect(),
    ))
}

/// The sha256 of the state string, as lowercase hexadecimal.
fn state_sha256(state: &str) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(state.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn usage_fields(usage: &Usage) -> Vec<String> {
    // The `batches` vector is deliberately collapsed to its count: batching is
    // a plan non-goal, and `JudgeTrace::batches` (the per-round detail) is
    // compared.  Listing `batches` keeps a new `Usage` field a compile error.
    let Usage {
        requests,
        judgments,
        input_tokens,
        output_tokens,
        batches,
        // Not part of the compared surface: the reference has no skip policy,
        // so every dump produced here is empty.  Listing it keeps the pattern
        // exhaustive when `Usage` grows again.
        skipped_ids: _,
    } = usage;
    vec![
        requests.to_string(),
        judgments.to_string(),
        input_tokens.to_string(),
        output_tokens.to_string(),
        batches.len().to_string(),
    ]
}

/// One `RetrievalTrace`, in the reference dict's key order (`sag2.py:969-980`).
///
/// The pattern lists every field, so adding one to `RetrievalTrace` stops this
/// dump compiling instead of silently dropping it from the compared surface.
/// `term_scores` omits `ExpansionTerm::idf` because the reference's
/// `expansion_terms` record never carries it; see the module docs.
fn retrieval_json(trace: &RetrievalTrace) -> String {
    let RetrievalTrace {
        stage,
        hop,
        count,
        candidate_document_ids,
        candidate_ids,
        terms,
        term_scores,
        expansion_queries,
    } = trace;
    let mut object = Object::new();
    object.insert("stage", Value::Str(stage.to_string()));
    object.insert("hop", Value::Int(i64::from(*hop)));
    object.insert("count", Value::Int(as_int(*count)));
    object.insert(
        "candidate_document_ids",
        Value::Array(
            candidate_document_ids
                .iter()
                .copied()
                .map(Value::Int)
                .collect(),
        ),
    );
    object.insert(
        "candidate_ids",
        Value::Array(candidate_ids.iter().copied().map(Value::Int).collect()),
    );
    object.insert(
        "terms",
        Value::Array(terms.iter().map(|term| Value::Str(term.clone())).collect()),
    );
    object.insert(
        "term_scores",
        Value::Array(term_scores.iter().map(term_json).collect()),
    );
    object.insert(
        "expansion_queries",
        Value::Array(expansion_queries.iter().map(query_json).collect()),
    );
    compact_json(&Value::Object(object))
}

/// One `term_scores` entry (`sag2.py:647-660`, then `:656`'s scored record).
///
/// `idf` is bound explicitly to `_`: it is the one field the reference record
/// does not carry, and the omission is deliberate (see the module docs).  A new
/// `ExpansionTerm` field still fails the pattern.
fn term_json(term: &ExpansionTerm) -> Value {
    let ExpansionTerm {
        term,
        score,
        unweighted_score,
        seed_weight,
        seed_jev_score,
        idf: _,
        term_frequency,
        document_frequency,
        query_context_score,
        seed_document_id,
        kind,
        name,
    } = term;
    let mut object = Object::new();
    object.insert("term", Value::Str(term.clone()));
    object.insert("score", Value::Float(*score));
    object.insert("unweighted_score", Value::Float(*unweighted_score));
    object.insert("seed_weight", Value::Float(*seed_weight));
    object.insert("seed_jev_score", Value::Float(*seed_jev_score));
    object.insert("term_frequency", Value::Int(*term_frequency));
    object.insert("document_frequency", Value::Int(*document_frequency));
    object.insert("query_context_score", Value::Float(*query_context_score));
    object.insert("seed_document_id", Value::Int(*seed_document_id));
    object.insert("kind", Value::Str(kind.as_str().to_owned()));
    // The reference adds the key only for name-phrase terms (`sag2.py:659`).
    if let Some(name) = name {
        object.insert("name", Value::Str(name.clone()));
    }
    Value::Object(object)
}

/// One `expansion_queries` entry (`sag2.py:723-733`).
fn query_json(query: &ExpansionQuery) -> Value {
    let ExpansionQuery {
        term,
        term_rank,
        kind,
        match_expression,
        ranking_expression,
        retrieved_count,
        selected,
    } = query;
    let mut object = Object::new();
    object.insert("term", Value::Str(term.clone()));
    object.insert("term_rank", Value::Int(as_int(*term_rank)));
    object.insert("kind", Value::Str(kind.as_str().to_owned()));
    object.insert("match_expression", Value::Str(match_expression.clone()));
    object.insert("ranking_expression", Value::Str(ranking_expression.clone()));
    object.insert("retrieved_count", Value::Int(as_int(*retrieved_count)));
    object.insert(
        "selected",
        Value::Array(
            selected
                .iter()
                .map(|selected| {
                    let Selected {
                        document_id,
                        bm25_rank,
                        bm25_score,
                    } = selected;
                    let mut entry = Object::new();
                    entry.insert("document_id", Value::Int(*document_id));
                    entry.insert("bm25_rank", Value::Int(as_int(*bm25_rank)));
                    entry.insert("bm25_score", Value::Float(*bm25_score));
                    Value::Object(entry)
                })
                .collect(),
        ),
    );
    Value::Object(object)
}

/// One `JudgeTrace` (`sag2.py:1014-1031`), with the variant's implicit stage.
///
/// The pattern lists every field, so a new `JudgeTrace` field is a compile
/// error here rather than a silent gap in the comparison.
fn judge_json(trace: &JudgeTrace) -> String {
    let JudgeTrace {
        hop,
        count,
        carried_seed_count,
        protected_bm25_count,
        evidence_ids,
        scores,
        batches,
    } = trace;
    let mut object = Object::new();
    object.insert("stage", Value::Str("jev".to_owned()));
    object.insert("hop", Value::Int(i64::from(*hop)));
    object.insert("count", Value::Int(as_int(*count)));
    object.insert(
        "carried_seed_count",
        Value::Int(as_int(*carried_seed_count)),
    );
    object.insert(
        "protected_bm25_count",
        Value::Int(as_int(*protected_bm25_count)),
    );
    object.insert(
        "evidence_ids",
        Value::Array(evidence_ids.iter().copied().map(Value::Int).collect()),
    );
    object.insert(
        "scores",
        Value::Array(
            scores
                .iter()
                .map(|score| {
                    let TraceScore { id, score } = score;
                    let mut entry = Object::new();
                    entry.insert("id", Value::Int(*id));
                    entry.insert("score", Value::Float(*score));
                    Value::Object(entry)
                })
                .collect(),
        ),
    );
    object.insert(
        "batches",
        Value::Array(batches.iter().map(batch_json).collect()),
    );
    compact_json(&Value::Object(object))
}

/// One batch detail (`sag2.py:904-913`); the pattern is exhaustive for the
/// same reason as [`judge_json`].
fn batch_json(detail: &BatchDetail) -> Value {
    let BatchDetail {
        candidate_count,
        estimated_input_tokens,
        request_attempts,
        http_attempts,
        failed_attempts,
        input_tokens,
        output_tokens,
        model,
    } = detail;
    let mut object = Object::new();
    object.insert("candidate_count", Value::Int(as_int(*candidate_count)));
    object.insert(
        "estimated_input_tokens",
        Value::Int(as_int(*estimated_input_tokens)),
    );
    object.insert("request_attempts", Value::Int(as_int(*request_attempts)));
    object.insert("http_attempts", Value::Int(as_int(*http_attempts)));
    object.insert("failed_attempts", Value::Object(failed_attempts.clone()));
    object.insert("input_tokens", Value::Int(as_int(*input_tokens)));
    object.insert("output_tokens", Value::Int(as_int(*output_tokens)));
    object.insert("model", Value::Str(model.clone()));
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
        SearchError::Judge(JudgeError::ClientClosed { .. }) => "judge_client_closed",
        SearchError::Judge(JudgeError::Retryable { .. }) => "judge_retryable",
        SearchError::Judge(JudgeError::Transport { .. }) => "judge_transport",
        SearchError::Judge(JudgeError::Fatal { .. }) => "judge_fatal",
        SearchError::Judge(JudgeError::Cancelled) => "judge_cancelled",
        SearchError::Judge(JudgeError::Deadline { .. }) => "judge_deadline",
        SearchError::Dpp(_) => "dpp",
        SearchError::Cancelled => "cancelled",
        SearchError::IndexChanged => "index_changed",
        _ => "other",
    }
}
