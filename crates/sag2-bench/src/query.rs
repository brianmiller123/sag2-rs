//! The `query` subcommand: per-query latency and deterministic search counts.
//!
//! Requested counts come only from the public `SearchResult` (plan DB-4/DB-5):
//! the trace's retrieval records (`count`, `expansion_queries.len()`) and
//! judge records (`count`, the candidates scored), plus the distinct hops that
//! produced them.
//! `result.elapsed_ms` is reported next to the outer wall-clock samples and is
//! not used for anything else.
//!
//! Measurement protocol: one warmup pass over the whole query set is
//! discarded, then `--repeat` measured passes are timed.  Each query's
//! `p50`/`p95` are the nearest-rank percentiles of its own samples, and `qps`
//! is total measured query executions over the summed measured wall time.
//!
//! Counts are deterministic and are therefore checked for drift across the
//! measured passes; a mismatch exits `3` rather than printing the first pass.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use sag2::{
    open_existing, search, Candidate, CorpusIndex, IndexOptions, Judge, JudgeError, Profile,
    QueryMode, RoundUsage, SearchOptions, SearchResult, TraceEntry,
};

use crate::metrics::{parse_queries, percentile, QueryRow};
use crate::stats::Timer;
use crate::{set_once, value, Failure, Format};

/// The model name stamped on `RankJudge`'s candidates and batches.
pub(crate) const JUDGE_MODEL: &str = "deterministic-rank-stub";

/// The one-line description of the judge that the report and `--help` print.
///
/// Recall is computed on the ranked lists this judge leaves behind, so the
/// numbers are a property of the search loop's *ordering*, not of relevance:
/// a real relevance model would be needed for a meaningful R@k.
pub(crate) const JUDGE_NOTE: &str = "RankJudge is a deterministic measurement stub: it scores \
candidate i of n as 1.0 - i / n and makes no model call, so its RoundUsage is empty. The real \
counter is JudgeTrace.count (candidates scored); judge batch and token totals are not \
measurements of a real judge path. R@k and MRR under it measure the search loop's ordering, \
not relevance.";

/// The measuring judge: deterministic, network-free, zero tokens.
///
/// This is a **measurement stub, not a relevance model**.  It assigns
/// `1.0 - i / n` to candidate `i` of `n` in the order `search` handed them
/// over, which preserves the search loop's own ordering through `ranked()`
/// (descending `jev_score`, then `fusion_score`, then chunk id).  It exists so
/// the query and recall harnesses can run the full `search` loop offline with
/// a fixed `Judge`; it returns an empty `RoundUsage` because it calls no model,
/// so no batch or token column can be read as a real-judge measurement.
pub(crate) struct RankJudge;

impl Judge for RankJudge {
    fn score(
        &self,
        _query: &str,
        candidates: &[Candidate],
        _evidence: &[Candidate],
        _context: Option<&sag2::SearchContext>,
    ) -> Result<(Vec<Candidate>, RoundUsage), JudgeError> {
        let total = candidates.len();
        let mut scored = Vec::with_capacity(total);
        for (position, candidate) in candidates.iter().enumerate() {
            let mut candidate = candidate.clone();
            candidate.jev_score = if total == 0 {
                0.0
            } else {
                1.0 - position as f64 / total as f64
            };
            candidate.jev_model = Some(JUDGE_MODEL.to_owned());
            scored.push(candidate);
        }
        let usage = RoundUsage::default();
        Ok((scored, usage))
    }
}

/// The `query` usage text.
const QUERY_USAGE: &str =
    "sag2-bench query --index <path> --queries <tsv> [options]\n\n\
--queries is required: the public corpus API lists statistics but not chunk\ntitles, so the harness cannot synthesise a query set from an index.  The file\nexpects `qid<TAB>query` rows; `#` comments and blank lines are skipped.\n\n\
options:\n  \
--index <path>       existing index (from `build --keep`)\n  \
--queries <tsv>      query set (required)\n  \
--profile <id>       validation profile (default sag2-zh-v1)\n  \
--query-mode <mode>  lexical (default) or phrase3\n  \
--candidate-k <n>    candidates per round and in the result (default 100)\n  \
--max-hops <n>       expansion rounds, 0..=2 (default 2)\n  \
--repeat <n>         measured passes after one discarded warmup (default 3)\n  \
--format <tsv|md>    report layout (default tsv)\n\n\
One warmup pass over the whole query set is discarded.  Every body row is one\n\
query; the `mean` row is the arithmetic mean of those rows, not a second\n\
measurement.  Per query:\n  \
hops              distinct hop labels in SearchResult.trace (a single-hop\n                    \
search prints 1, including at --max-hops 0)\n  \
p50_ms / p95_ms   nearest-rank percentiles of that query's --repeat samples\n  \
retrieval_count   mean RetrievalTrace.count over its retrieval records\n  \
expansion_queries total expansion queries over its retrieval records\n  \
judge_candidates  total candidates the judge scored (JudgeTrace.count)\n  \
elapsed_ms        mean SearchResult.elapsed_ms over the measured passes\n\
`# qps` is measured query executions per second over the summed measured wall\n\
time.  Counts are deterministic and are checked for drift across passes; a\n\
drift exits 3.  The judge is a stub that makes no model call, so judge batch\n\
and token totals are not measurements of a real judge path.";

/// A parsed `query` command line.
#[derive(Debug)]
struct Config {
    index: PathBuf,
    queries: PathBuf,
    profile: Profile,
    query_mode: QueryMode,
    candidate_k: usize,
    max_hops: u8,
    repeat: usize,
    format: Format,
}

/// The outcome of parsing `query` arguments.
#[derive(Debug)]
enum Parsed {
    /// `--help` was given.
    Help,
    /// Run with this configuration.
    Query(Config),
}

/// The deterministic counts one query produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counts {
    hops: usize,
    retrieval_sum: usize,
    retrievals: usize,
    expansion_queries: usize,
    judge_candidates: usize,
}

impl Counts {
    /// Read the counts out of a `SearchResult`'s trace.
    fn from_result(result: &SearchResult) -> Counts {
        let mut hops = BTreeSet::new();
        let mut retrieval_sum = 0;
        let mut retrievals = 0;
        let mut expansion_queries = 0;
        let mut judge_candidates = 0;
        for entry in &result.trace {
            match entry {
                TraceEntry::Retrieval(trace) => {
                    hops.insert(trace.hop);
                    retrieval_sum += trace.count;
                    retrievals += 1;
                    expansion_queries += trace.expansion_queries.len();
                }
                TraceEntry::Judge(trace) => {
                    hops.insert(trace.hop);
                    judge_candidates += trace.count;
                }
            }
        }
        Counts {
            hops: hops.len(),
            retrieval_sum,
            retrievals,
            expansion_queries,
            judge_candidates,
        }
    }

    /// The mean number of candidates each retrieval record returned.
    fn mean_retrieval_count(&self) -> f64 {
        if self.retrievals == 0 {
            0.0
        } else {
            self.retrieval_sum as f64 / self.retrievals as f64
        }
    }
}

/// One query's samples and counts across the measured passes.
struct Measurement {
    qid: String,
    query: String,
    counts: Counts,
    samples: Vec<f64>,
    elapsed: Vec<u64>,
}

/// Run the `query` subcommand.
pub(crate) fn run(args: &[String]) -> Result<(), Failure> {
    match parse(args).map_err(Failure::Usage)? {
        Parsed::Help => {
            println!("{QUERY_USAGE}");
            Ok(())
        }
        Parsed::Query(config) => execute(&config).map_err(Failure::Runtime),
    }
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let defaults = SearchOptions::default();
    let profile_default = IndexOptions::default().profile;
    let mut index: Option<PathBuf> = None;
    let mut queries: Option<PathBuf> = None;
    let mut profile: Option<Profile> = None;
    let mut query_mode: Option<QueryMode> = None;
    let mut candidate_k: Option<usize> = None;
    let mut max_hops: Option<u8> = None;
    let mut repeat: Option<usize> = None;
    let mut format: Option<Format> = None;
    let mut position = 0;
    while position < args.len() {
        match args[position].as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--index" => {
                let path = PathBuf::from(value(args, &mut position, "--index", QUERY_USAGE)?);
                set_once(&mut index, "--index", QUERY_USAGE, path)?;
            }
            "--queries" => {
                let path = PathBuf::from(value(args, &mut position, "--queries", QUERY_USAGE)?);
                set_once(&mut queries, "--queries", QUERY_USAGE, path)?;
            }
            "--profile" => {
                let text = value(args, &mut position, "--profile", QUERY_USAGE)?;
                let parsed = text
                    .parse::<Profile>()
                    .map_err(|error| format!("--profile: {error}"))?;
                set_once(&mut profile, "--profile", QUERY_USAGE, parsed)?;
            }
            "--query-mode" => {
                let text = value(args, &mut position, "--query-mode", QUERY_USAGE)?;
                let parsed = parse_query_mode(text)?;
                set_once(&mut query_mode, "--query-mode", QUERY_USAGE, parsed)?;
            }
            "--candidate-k" => {
                let text = value(args, &mut position, "--candidate-k", QUERY_USAGE)?;
                let parsed: usize = text
                    .parse()
                    .map_err(|_| format!("--candidate-k: {text:?} is not a positive integer"))?;
                if parsed == 0 {
                    return Err("--candidate-k must be at least 1".to_owned());
                }
                // SQLite takes a signed 64-bit LIMIT; above `i64::MAX` it wraps
                // negative (unbounded) and the expansion interleave has no
                // reachable end, so reject the value at parse time.
                if parsed > i64::MAX as usize {
                    return Err(format!(
                        "--candidate-k must be at most {} (SQLite's LIMIT is a signed 64-bit integer)",
                        i64::MAX
                    ));
                }
                set_once(&mut candidate_k, "--candidate-k", QUERY_USAGE, parsed)?;
            }
            "--max-hops" => {
                let text = value(args, &mut position, "--max-hops", QUERY_USAGE)?;
                let parsed: u8 = text
                    .parse()
                    .map_err(|_| format!("--max-hops: {text:?} is not an integer"))?;
                if parsed > 2 {
                    return Err("--max-hops must be 0, 1 or 2".to_owned());
                }
                set_once(&mut max_hops, "--max-hops", QUERY_USAGE, parsed)?;
            }
            "--repeat" => {
                let text = value(args, &mut position, "--repeat", QUERY_USAGE)?;
                let parsed: usize = text
                    .parse()
                    .map_err(|_| format!("--repeat: {text:?} is not a positive integer"))?;
                if parsed == 0 {
                    return Err("--repeat must be at least 1".to_owned());
                }
                set_once(&mut repeat, "--repeat", QUERY_USAGE, parsed)?;
            }
            "--format" => {
                let text = value(args, &mut position, "--format", QUERY_USAGE)?;
                let parsed = match text {
                    "tsv" => Format::Tsv,
                    "md" => Format::Md,
                    other => {
                        return Err(format!("--format: {other:?} is neither \"tsv\" nor \"md\""))
                    }
                };
                set_once(&mut format, "--format", QUERY_USAGE, parsed)?;
            }
            flag => return Err(format!("unknown argument {flag}\n{QUERY_USAGE}")),
        }
        position += 1;
    }
    let index = index.ok_or_else(|| format!("--index is required\n{QUERY_USAGE}"))?;
    let queries = queries.ok_or_else(|| format!("--queries is required\n{QUERY_USAGE}"))?;
    Ok(Parsed::Query(Config {
        index,
        queries,
        profile: profile.unwrap_or(profile_default),
        query_mode: query_mode.unwrap_or(defaults.query_mode),
        candidate_k: candidate_k.unwrap_or(defaults.candidate_k),
        max_hops: max_hops.unwrap_or(defaults.max_hops),
        repeat: repeat.unwrap_or(3),
        format: format.unwrap_or(Format::Tsv),
    }))
}

/// Parse `lexical` or `phrase3`, matching the `QueryMode` variants.
fn parse_query_mode(text: &str) -> Result<QueryMode, String> {
    match text {
        "lexical" => Ok(QueryMode::Lexical),
        "phrase3" => Ok(QueryMode::Phrase3),
        other => Err(format!(
            "--query-mode: {other:?} is neither \"lexical\" nor \"phrase3\""
        )),
    }
}

fn execute(config: &Config) -> Result<(), String> {
    let text = fs::read_to_string(&config.queries).map_err(|error| {
        format!(
            "cannot read queries file {}: {error}",
            config.queries.display()
        )
    })?;
    let rows = parse_queries(&text, false)
        .map_err(|error| format!("{}: {error}", config.queries.display()))?;
    let index = open_existing(&config.index, config.profile)
        .map_err(|error| format!("cannot open {}: {error}", config.index.display()))?;
    let options = SearchOptions {
        candidate_k: config.candidate_k,
        max_hops: config.max_hops,
        query_mode: config.query_mode,
        ..SearchOptions::default()
    };
    let judge = RankJudge;

    // Warmup: one pass over the whole set, discarded.
    for row in &rows {
        run_search(&index, &judge, row, &options)?;
    }

    let mut measurements: Vec<Option<Measurement>> = rows.iter().map(|_| None).collect();
    let mut measured_ms = 0.0;
    for _pass in 0..config.repeat {
        for (slot, row) in measurements.iter_mut().zip(rows.iter()) {
            let timer = Timer::start();
            let result = run_search(&index, &judge, row, &options)?;
            let wall_ms = timer.elapsed_ms();
            measured_ms += wall_ms;
            let counts = Counts::from_result(&result);
            match slot {
                None => {
                    *slot = Some(Measurement {
                        qid: row.qid.clone(),
                        query: row.query.clone(),
                        counts,
                        samples: vec![wall_ms],
                        elapsed: vec![result.elapsed_ms],
                    });
                }
                Some(measurement) => {
                    if measurement.counts != counts {
                        return Err(format!(
                            "{}: search counts differ between passes ({:?} vs {:?}); \
                             the counts are supposed to be deterministic",
                            row.qid, measurement.counts, counts
                        ));
                    }
                    measurement.samples.push(wall_ms);
                    measurement.elapsed.push(result.elapsed_ms);
                }
            }
        }
    }
    let measurements: Vec<Measurement> = measurements
        .into_iter()
        .map(|measurement| measurement.expect("every pass fills every slot"))
        .collect();
    let executions = rows.len().saturating_mul(config.repeat);
    let qps = if measured_ms > 0.0 {
        executions as f64 / (measured_ms / 1000.0)
    } else {
        0.0
    };
    print_report(config, &rows, &measurements, qps);
    Ok(())
}

/// Run one query and turn a search failure into a message naming the query.
fn run_search(
    index: &CorpusIndex,
    judge: &RankJudge,
    row: &QueryRow,
    options: &SearchOptions,
) -> Result<SearchResult, String> {
    search(index, judge, &row.query, options)
        .map_err(|error| format!("query {} ({}): {error}", row.qid, row.query))
}

/// One reported row: the per-query values and the mean row.
struct Row {
    qid: String,
    query: String,
    hops: f64,
    p50_ms: f64,
    p95_ms: f64,
    retrieval_count: f64,
    expansion_queries: f64,
    judge_candidates: f64,
    elapsed_ms: f64,
}

fn rows(measurements: &[Measurement]) -> Vec<Row> {
    let mut rows: Vec<Row> = measurements
        .iter()
        .map(|measurement| {
            let mut sorted = measurement.samples.clone();
            sorted.sort_by(f64::total_cmp);
            let elapsed = if measurement.elapsed.is_empty() {
                0.0
            } else {
                measurement.elapsed.iter().sum::<u64>() as f64 / measurement.elapsed.len() as f64
            };
            Row {
                qid: measurement.qid.clone(),
                query: measurement.query.clone(),
                hops: measurement.counts.hops as f64,
                p50_ms: percentile(&sorted, 0.5),
                p95_ms: percentile(&sorted, 0.95),
                retrieval_count: measurement.counts.mean_retrieval_count(),
                expansion_queries: measurement.counts.expansion_queries as f64,
                judge_candidates: measurement.counts.judge_candidates as f64,
                elapsed_ms: elapsed,
            }
        })
        .collect();
    if !rows.is_empty() {
        let count = rows.len() as f64;
        let mean = Row {
            qid: "mean".to_owned(),
            query: "-".to_owned(),
            hops: rows.iter().map(|row| row.hops).sum::<f64>() / count,
            p50_ms: rows.iter().map(|row| row.p50_ms).sum::<f64>() / count,
            p95_ms: rows.iter().map(|row| row.p95_ms).sum::<f64>() / count,
            retrieval_count: rows.iter().map(|row| row.retrieval_count).sum::<f64>() / count,
            expansion_queries: rows.iter().map(|row| row.expansion_queries).sum::<f64>() / count,
            judge_candidates: rows.iter().map(|row| row.judge_candidates).sum::<f64>() / count,
            elapsed_ms: rows.iter().map(|row| row.elapsed_ms).sum::<f64>() / count,
        };
        rows.push(mean);
    }
    rows
}

fn print_report(config: &Config, queries: &[QueryRow], measurements: &[Measurement], qps: f64) {
    let rows = rows(measurements);
    match config.format {
        Format::Tsv => {
            println!("# sag2-bench query");
            println!("# index: {}", config.index.display());
            println!("# queries: {}", queries.len());
            println!("# profile: {}", config.profile);
            println!("# query_mode: {}", query_mode_label(config.query_mode));
            println!("# candidate_k: {}", config.candidate_k);
            println!("# max_hops: {}", config.max_hops);
            println!("# repeat: {}", config.repeat);
            println!("# samples_per_query: {}", config.repeat);
            println!("# judge: {JUDGE_NOTE}");
            println!("# qps: {qps:.3}");
            println!(
                "qid\tquery\thops\tp50_ms\tp95_ms\tretrieval_count\texpansion_queries\tjudge_candidates\telapsed_ms"
            );
            for row in &rows {
                println!(
                    "{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}",
                    row.qid,
                    row.query,
                    row.hops,
                    row.p50_ms,
                    row.p95_ms,
                    row.retrieval_count,
                    row.expansion_queries,
                    row.judge_candidates,
                    row.elapsed_ms
                );
            }
        }
        Format::Md => {
            println!("# sag2-bench query");
            println!();
            println!("- index: {}", config.index.display());
            println!("- queries: {}", queries.len());
            println!("- profile: {}", config.profile);
            println!("- query_mode: {}", query_mode_label(config.query_mode));
            println!("- candidate_k: {}", config.candidate_k);
            println!("- max_hops: {}", config.max_hops);
            println!("- repeat: {}", config.repeat);
            println!("- samples_per_query: {}", config.repeat);
            println!("- qps: {qps:.3}");
            println!("- judge: {JUDGE_NOTE}");
            println!();
            println!(
                "| qid | query | hops | p50_ms | p95_ms | retrieval_count | expansion_queries | judge_candidates | elapsed_ms |"
            );
            println!("|---|---|---:|---:|---:|---:|---:|---:|---:|");
            for row in &rows {
                println!(
                    "| {} | {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} |",
                    row.qid,
                    row.query,
                    row.hops,
                    row.p50_ms,
                    row.p95_ms,
                    row.retrieval_count,
                    row.expansion_queries,
                    row.judge_candidates,
                    row.elapsed_ms
                );
            }
        }
    }
}

fn query_mode_label(mode: QueryMode) -> &'static str {
    match mode {
        QueryMode::Lexical => "lexical",
        QueryMode::Phrase3 => "phrase3",
    }
}

#[cfg(test)]
mod tests {
    use super::{parse, query_mode_label, Counts, Parsed};
    use crate::Format;
    use sag2::QueryMode;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|argument| (*argument).to_owned()).collect()
    }

    #[test]
    fn queries_is_required() {
        let error = parse(&args(&["--index", "index.sqlite"])).expect_err("missing --queries");
        assert!(error.contains("--queries is required"), "{error}");
    }

    #[test]
    fn defaults_come_from_search_options() {
        let Parsed::Query(config) = parse(&args(&[
            "--index",
            "index.sqlite",
            "--queries",
            "queries.tsv",
        ]))
        .expect("parsed") else {
            panic!("expected a query configuration");
        };
        assert_eq!(config.candidate_k, 100);
        assert_eq!(config.max_hops, 2);
        assert_eq!(config.repeat, 3);
        assert_eq!(config.query_mode, QueryMode::Lexical);
        assert!(matches!(config.format, Format::Tsv));
    }

    #[test]
    fn max_hops_above_two_is_a_usage_error() {
        let error = parse(&args(&[
            "--index",
            "index.sqlite",
            "--queries",
            "queries.tsv",
            "--max-hops",
            "3",
        ]))
        .expect_err("hops above two");
        assert!(error.contains("0, 1 or 2"), "{error}");
    }

    #[test]
    fn a_candidate_k_beyond_sqlites_signed_range_is_a_usage_error() {
        // SQLite binds a signed 64-bit LIMIT; above `i64::MAX` the old parse
        // wrapped it negative ("no limit") and the expansion interleave had no
        // reachable end.
        let error = parse(&args(&[
            "--index",
            "index.sqlite",
            "--queries",
            "queries.tsv",
            "--candidate-k",
            "9223372036854775808",
        ]))
        .expect_err("a candidate count above i64::MAX is not a SQLite LIMIT");
        assert!(
            error.contains("--candidate-k must be at most 9223372036854775807"),
            "{error}"
        );
    }

    #[test]
    fn query_mode_rejects_unknown_modes() {
        let error = parse(&args(&[
            "--index",
            "index.sqlite",
            "--queries",
            "queries.tsv",
            "--query-mode",
            "fuzzy",
        ]))
        .expect_err("unknown mode");
        assert!(
            error.contains("neither \"lexical\" nor \"phrase3\""),
            "{error}"
        );
    }

    #[test]
    fn repeated_flags_are_rejected() {
        let error = parse(&args(&[
            "--index",
            "a",
            "--index",
            "b",
            "--queries",
            "queries.tsv",
        ]))
        .expect_err("repeated --index");
        assert!(error.contains("--index may be given only once"), "{error}");
    }

    #[test]
    fn empty_counts_have_no_retrieval_mean() {
        let counts = Counts {
            hops: 0,
            retrieval_sum: 0,
            retrievals: 0,
            expansion_queries: 0,
            judge_candidates: 0,
        };
        assert_eq!(counts.mean_retrieval_count(), 0.0);
    }

    #[test]
    fn query_mode_labels_are_the_flag_values() {
        assert_eq!(query_mode_label(QueryMode::Lexical), "lexical");
        assert_eq!(query_mode_label(QueryMode::Phrase3), "phrase3");
    }
}
