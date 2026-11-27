//! The `dump` subcommand: a machine-readable query-result surface.
//!
//! `sag2-cli search` prints a user-facing table (6 decimal places, no chunk
//! id); the differential harness needs the exact ids, order and `f64` bits the
//! retrieval produced, so this development tool prints them instead.  The
//! product CLI text is untouched.
//!
//! The output is TSV: `#` metadata lines, then one row per `(query, item)`:
//!
//! ```text
//! qid <TAB> item <TAB> a <TAB> b <TAB> ...
//! ```
//!
//! Fields are escaped (`\\`, `\t`, `\n`, `\r`) and floats use `{:?}`, the
//! shortest representation that round-trips, so a reader parses them back
//! losslessly.  The items are:
//!
//! | item | a | b | c | ... |
//! |---|---|---|---|---|
//! | `expression` | the FTS5 expression | | | |
//! | `hop0` | rank (0-based) | chunk id | document id | score |
//! | `pruning` | `not_attempted`/`rejected`/`accepted` | | | |
//! | `frequency` | term | count | | |
//! | `expansion.counts` | term rank (1-based) | term | kind, tf, df, seed document id, name present (0/1), name |
//! | `expansion.floats` | term rank | term | idf, context, unweighted, score, weight, seed jev |
//! | `term.meta` | term rank | term | kind, match expression, ranking expression, count |
//! | `term` | term rank | rank (0-based) | chunk id | document id, score |
//! | `interleave` | rank (0-based) | chunk id | document id, score, term, term rank, bm25 rank |
//! | `hop0.chunk` (`--source-dir` only) | rank (0-based) | chunk id | document id, title, heading, spans, characters, source id, content sha256, full-doc present (0/1) |
//! | `expression.error` / `terms.error` / `retrieve.error` / `expansion.terms.error` / `expansion.retrieve.error` | error class | detail |
//! | `frequency.error` | term | error class | detail |
//! | `term.error` | term rank | error class | detail |
//!
//! An error class is a stable, cross-implementation name (`sqlite`,
//! `unknown_alias`, `analysis`, …) so the comparator can compare identities
//! instead of parsing two languages' error spellings.  A `name present` field
//! of `0` means the term has no alias name; the following field is then empty,
//! so absence never collides with a literal `-`.
//!
//! `--max-hops 0` stops after the hop-0 items (`expression`, `hop0`,
//! `pruning`, `frequency`).  `--max-hops 1` adds `expansion_terms`,
//! `retrieve_expansion` and each per-term restricted ranking.
//!
//! No judge runs: the expansion hop's seeds are the first
//! [`sag2::DEFAULT_SEED_K`] hop-0 hits with `jev_score = 1 / (61 + rank)`, the
//! hop-0 fusion score.  The differential harness's reference driver uses the
//! same rule, so the seed inputs are identical on both sides.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;

use sag2::{
    open_recorded, CorpusIndex, ExpansionError, Hit, QueryError, QueryOptions, Seed,
    DEFAULT_EXPANSION_TERM_LIMIT, DEFAULT_SEED_K,
};

use crate::metrics::parse_queries;
use crate::{set_once, value, Failure};

/// The `dump` usage text.
const DUMP_USAGE: &str = "sag2-bench dump --index <path> --queries <tsv> [options]\n\n\
Emits TSV: `#` metadata, then one row per (query, item) with full-precision\n\
floats (`{:?}`) and escaped fields.  The items are documented in dump.rs.\n\n\
options:\n  \
--index <path>   existing index (from `build --keep` or `sag2-cli build`)\n  \
--queries <tsv>  query set (`qid<TAB>query`, `#` comments skipped)\n  \
--limit <n>      rows per retrieval (default 100; >= 100 enables pruning)\n  \
--max-hops <n>   0 = hop-0 only, 1 = hop-0 + expansion retrieval (default 1)\n  \
--source-dir <dir>  source tree of a contentless `source_dir` index; also emits\n\
                     `hop0.chunk` rows (content sha256).  A materialised index\n\
                     ignores it.\n\n\
Expansion uses no judge: the seed set is the first DEFAULT_SEED_K hop-0 hits\n\
with jev_score = 1/(61+rank), and the expansion term limit is\n\
DEFAULT_EXPANSION_TERM_LIMIT.";

/// A parsed `dump` command line.
#[derive(Debug, Clone)]
struct Config {
    index: PathBuf,
    queries: PathBuf,
    limit: usize,
    max_hops: u8,
    /// Source tree of a contentless index (`--source-dir`); `None` unchanged.
    source_dir: Option<PathBuf>,
}

/// The outcome of parsing `dump` arguments.
enum Parsed {
    /// `--help` was given.
    Help,
    /// Run with this configuration.
    Dump(Config),
}

/// Run the `dump` subcommand.
pub(crate) fn run(args: &[String]) -> Result<(), Failure> {
    match parse(args).map_err(Failure::Usage)? {
        Parsed::Help => {
            println!("{DUMP_USAGE}");
            Ok(())
        }
        Parsed::Dump(config) => execute(&config).map_err(Failure::Runtime),
    }
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut index: Option<PathBuf> = None;
    let mut queries: Option<PathBuf> = None;
    let mut limit: Option<usize> = None;
    let mut max_hops: Option<u8> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut position = 0;
    while position < args.len() {
        match args[position].as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--source-dir" => {
                let path = PathBuf::from(value(args, &mut position, "--source-dir", DUMP_USAGE)?);
                set_once(&mut source_dir, "--source-dir", DUMP_USAGE, path)?;
            }
            "--index" => {
                let path = PathBuf::from(value(args, &mut position, "--index", DUMP_USAGE)?);
                set_once(&mut index, "--index", DUMP_USAGE, path)?;
            }
            "--queries" => {
                let path = PathBuf::from(value(args, &mut position, "--queries", DUMP_USAGE)?);
                set_once(&mut queries, "--queries", DUMP_USAGE, path)?;
            }
            "--limit" => {
                let text = value(args, &mut position, "--limit", DUMP_USAGE)?;
                let parsed: usize = text
                    .parse()
                    .map_err(|_| format!("--limit: {text:?} is not a positive integer"))?;
                if parsed == 0 {
                    return Err("--limit must be at least 1".to_owned());
                }
                // SQLite takes a signed 64-bit LIMIT; above `i64::MAX` it wraps
                // negative and becomes unbounded.
                if parsed > i64::MAX as usize {
                    return Err(format!(
                        "--limit must be at most {} (SQLite's LIMIT is a signed 64-bit integer)",
                        i64::MAX
                    ));
                }
                set_once(&mut limit, "--limit", DUMP_USAGE, parsed)?;
            }
            "--max-hops" => {
                let text = value(args, &mut position, "--max-hops", DUMP_USAGE)?;
                let parsed: u8 = text
                    .parse()
                    .map_err(|_| format!("--max-hops: {text:?} is not an integer"))?;
                if parsed > 1 {
                    return Err("--max-hops must be 0 or 1".to_owned());
                }
                set_once(&mut max_hops, "--max-hops", DUMP_USAGE, parsed)?;
            }
            flag => return Err(format!("unknown argument {flag}\n{DUMP_USAGE}")),
        }
        position += 1;
    }
    Ok(Parsed::Dump(Config {
        index: index.ok_or_else(|| format!("--index is required\n{DUMP_USAGE}"))?,
        queries: queries.ok_or_else(|| format!("--queries is required\n{DUMP_USAGE}"))?,
        limit: limit.unwrap_or(sag2::DEFAULT_CANDIDATE_K),
        max_hops: max_hops.unwrap_or(1),
        source_dir,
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
    // One reader: the dump is a single-threaded observation, so a round-robin
    // pool would only add connections.  The ranking and statistics caches are
    // shared across readers and never change a result.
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

    // The request is not the mode: a materialised index clears it at open, so
    // the header and the extra `hop0.chunk` rows follow the **effective**
    // mode.  A wrong tree passed to a materialised index therefore produces
    // the same bytes as passing none, exactly like its rows.
    let mut effective = config.clone();
    effective.source_dir = index.source_dir().map(std::path::Path::to_path_buf);

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    header(&mut out, &effective).map_err(|error| format!("cannot write the dump: {error}"))?;
    for row in &rows {
        dump_query(&index, &mut out, &effective, &row.qid, &row.query)
            .map_err(|error| format!("{}: {error}", row.qid))?;
    }
    out.flush()
        .map_err(|error| format!("cannot write the dump: {error}"))
}

fn header(out: &mut impl Write, config: &Config) -> io::Result<()> {
    writeln!(out, "# sag2-bench dump")?;
    writeln!(
        out,
        "# index {}",
        escape(&config.index.display().to_string())
    )?;
    writeln!(
        out,
        "# queries {}",
        escape(&config.queries.display().to_string())
    )?;
    writeln!(out, "# limit {}", config.limit)?;
    writeln!(out, "# max_hops {}", config.max_hops)?;
    writeln!(out, "# seed_k {DEFAULT_SEED_K}")?;
    writeln!(out, "# expansion_term_limit {DEFAULT_EXPANSION_TERM_LIMIT}")?;
    if let Some(source_dir) = &config.source_dir {
        writeln!(
            out,
            "# source_dir {}",
            escape(&source_dir.display().to_string())
        )?;
    }
    writeln!(out, "# columns qid<TAB>item<TAB>fields...")?;
    Ok(())
}

/// One query's dump: `sag2.py:454-549` and `:585-754` without a judge.
fn dump_query(
    index: &CorpusIndex,
    out: &mut impl Write,
    config: &Config,
    qid: &str,
    query: &str,
) -> Result<(), String> {
    let expression = match index.match_query(query) {
        Ok(expression) => expression,
        Err(error) => {
            emit_error(
                out,
                qid,
                "expression.error",
                expansion_class(&error),
                &error,
            )
            .map_err(io_text)?;
            return Ok(());
        }
    };
    emit(out, qid, "expression", std::slice::from_ref(&expression)).map_err(io_text)?;

    // `frequency(term)` per query term (`sag2.py:577-583`).  The stream is
    // deduplicated in first-appearance order, like `match_query`.
    match index.query_terms(query) {
        Ok(terms) => {
            let mut seen = BTreeSet::new();
            for term in terms {
                if !seen.insert(term.clone()) {
                    continue;
                }
                match index.frequency(&term) {
                    Ok(count) => {
                        emit(out, qid, "frequency", &[term, count.to_string()]).map_err(io_text)?
                    }
                    Err(error) => {
                        emit(
                            out,
                            qid,
                            "frequency.error",
                            &[term, query_class(&error).to_owned(), error.to_string()],
                        )
                        .map_err(io_text)?;
                    }
                }
            }
        }
        Err(error) => {
            emit_error(out, qid, "terms.error", "analysis", &error).map_err(io_text)?;
        }
    }

    let excluded = BTreeSet::new();
    let hop0 = match index.retrieve_with_decision(&expression, &excluded, config.limit) {
        Ok(retrieval) => retrieval,
        Err(error) => {
            emit_error(out, qid, "retrieve.error", query_class(&error), &error).map_err(io_text)?;
            return Ok(());
        }
    };
    for (rank, hit) in hop0.hits.iter().enumerate() {
        emit_row(out, qid, "hop0", rank, hit).map_err(io_text)?;
    }
    // `--source-dir` makes the reader materialise every chunk from the source
    // tree; these rows pin what it produced byte for byte (the content by its
    // sha256), so the differential can compare bodies without shipping them.
    if config.source_dir.is_some() {
        for (rank, hit) in hop0.hits.iter().enumerate() {
            emit_chunk_row(out, qid, rank, hit).map_err(io_text)?;
        }
    }
    emit(out, qid, "pruning", &[hop0.pruning.as_str().to_owned()]).map_err(io_text)?;
    if config.max_hops == 0 {
        return Ok(());
    }

    let seeds = seeds(&hop0.hits);
    let terms = match index.expansion_terms(query, &seeds, DEFAULT_EXPANSION_TERM_LIMIT) {
        Ok(terms) => terms,
        Err(error) => {
            emit_error(
                out,
                qid,
                "expansion.terms.error",
                expansion_class(&error),
                &error,
            )
            .map_err(io_text)?;
            return Ok(());
        }
    };
    for (position, term) in terms.iter().enumerate() {
        let rank = (position + 1).to_string();
        let (name_present, name) = match &term.name {
            Some(name) => ("1".to_owned(), name.clone()),
            None => ("0".to_owned(), String::new()),
        };
        emit(
            out,
            qid,
            "expansion.counts",
            &[
                rank.clone(),
                term.term.clone(),
                term.kind.as_str().to_owned(),
                term.term_frequency.to_string(),
                term.document_frequency.to_string(),
                term.seed_document_id.to_string(),
                name_present,
                name,
            ],
        )
        .map_err(io_text)?;
        emit(
            out,
            qid,
            "expansion.floats",
            &[
                rank,
                term.term.clone(),
                float(term.idf),
                float(term.query_context_score),
                float(term.unweighted_score),
                float(term.score),
                float(term.seed_weight),
                float(term.seed_jev_score),
            ],
        )
        .map_err(io_text)?;
    }

    // `seen` is every hop-0 hit: `search_sag2` updates it after hop 0
    // (`sag2.py:1023`).
    let seen: BTreeSet<i64> = hop0.hits.iter().map(|hit| hit.id).collect();
    let (hits, queries) = match index.retrieve_expansion(&expression, &terms, &seen, config.limit) {
        Ok(result) => result,
        Err(error) => {
            emit_error(
                out,
                qid,
                "expansion.retrieve.error",
                expansion_class(&error),
                &error,
            )
            .map_err(io_text)?;
            return Ok(());
        }
    };
    for query in &queries {
        emit(
            out,
            qid,
            "term.meta",
            &[
                query.term_rank.to_string(),
                query.term.clone(),
                query.kind.as_str().to_owned(),
                query.match_expression.clone(),
                query.ranking_expression.clone(),
                query.retrieved_count.to_string(),
            ],
        )
        .map_err(io_text)?;
        // The per-term restricted ranking is the list `retrieve_expansion`
        // interleaved from; the second call is the same cache key, so it reads
        // the ranking the hop already computed.
        match index.retrieve(
            &query.ranking_expression,
            &seen,
            config.limit,
            Some(&query.term),
        ) {
            Ok(rows) => {
                for (rank, hit) in rows.iter().enumerate() {
                    emit(
                        out,
                        qid,
                        "term",
                        &[
                            query.term_rank.to_string(),
                            rank.to_string(),
                            hit.id.to_string(),
                            hit.document_id.to_string(),
                            float(hit.score),
                        ],
                    )
                    .map_err(io_text)?;
                }
            }
            Err(error) => {
                emit(
                    out,
                    qid,
                    "term.error",
                    &[
                        query.term_rank.to_string(),
                        query_class(&error).to_owned(),
                        error.to_string(),
                    ],
                )
                .map_err(io_text)?;
            }
        }
    }
    for (rank, hit) in hits.iter().enumerate() {
        emit(
            out,
            qid,
            "interleave",
            &[
                rank.to_string(),
                hit.id.to_string(),
                hit.document_id.to_string(),
                float(hit.score),
                hit.expansion_term.clone(),
                hit.expansion_term_rank.to_string(),
                hit.expansion_bm25_rank.to_string(),
            ],
        )
        .map_err(io_text)?;
    }
    Ok(())
}

/// The cross-implementation error class for a read-path failure.
///
/// The differential comparator compares identities, not two languages' error
/// spellings, so this vocabulary is the port's half of the contract; the
/// reference driver maps its exceptions onto the same names.
pub(crate) fn query_class(error: &QueryError) -> &'static str {
    match error {
        QueryError::Sqlite(_) => "sqlite",
        QueryError::InvalidRankStats => "invalid_rank_stats",
        QueryError::MalformedRow { .. } => "malformed_row",
        QueryError::MissingChunk(_) => "missing_chunk",
        QueryError::SourceMissing { .. } => "source_missing",
        QueryError::SourceIo { .. } => "source_io",
        QueryError::SourcePath { .. } => "source_path",
        QueryError::SourceChanged { .. } => "source_changed",
        QueryError::SourceNotUtf8 { .. } => "source_not_utf8",
        QueryError::SourceSpans { .. } => "source_spans",
        QueryError::IndexReplaced { .. } => "index_replaced",
        QueryError::IndexUnreadable { .. } => "index_unreadable",
        QueryError::Pool(_) => "pool",
        _ => "other",
    }
}

pub(crate) fn expansion_class(error: &ExpansionError) -> &'static str {
    match error {
        ExpansionError::Query(inner) => query_class(inner),
        ExpansionError::UnknownAlias(_) => "unknown_alias",
        ExpansionError::Analysis(_) => "analysis",
    }
}

fn emit_error(
    out: &mut impl Write,
    qid: &str,
    item: &str,
    class: &str,
    error: &impl std::fmt::Display,
) -> io::Result<()> {
    emit(out, qid, item, &[class.to_owned(), error.to_string()])
}

/// The expansion hop's seed set (`search_sag2`'s frontier, judge replaced).
fn seeds(hits: &[Hit]) -> Vec<Seed> {
    hits.iter()
        .take(DEFAULT_SEED_K)
        .enumerate()
        .map(|(position, hit)| Seed {
            document_id: hit.document_id,
            // `fusion_score = 1 / (61 + i)` (`sag2.py:976`): the reference's
            // hop-0 weighting, used here because no judge runs.
            jev_score: 1.0 / (61.0 + position as f64),
            content: hit.content.clone(),
        })
        .collect()
}

fn emit_row(out: &mut impl Write, qid: &str, item: &str, rank: usize, hit: &Hit) -> io::Result<()> {
    emit(
        out,
        qid,
        item,
        &[
            rank.to_string(),
            hit.id.to_string(),
            hit.document_id.to_string(),
            float(hit.score),
        ],
    )
}

/// One materialised chunk: every `Hit` field a contentless reader rebuilt,
/// plus the sha256 of `content` so the body compares without being shipped.
///
/// `spans` is the compact JSON the `chunks` row stores, `full-doc present` is
/// `0` for a contentless index (the row has no `full_doc`), and `content` is
/// summarised by [`sha256_hex`].
fn emit_chunk_row(out: &mut impl Write, qid: &str, rank: usize, hit: &Hit) -> io::Result<()> {
    let spans = sag2_json::compact_json(&sag2_json::Value::Array(
        hit.spans
            .iter()
            .map(|&(start, end)| {
                sag2_json::Value::Array(vec![
                    sag2_json::Value::Int(start as i64),
                    sag2_json::Value::Int(end as i64),
                ])
            })
            .collect(),
    ));
    emit(
        out,
        qid,
        "hop0.chunk",
        &[
            rank.to_string(),
            hit.id.to_string(),
            hit.document_id.to_string(),
            hit.title.clone(),
            hit.heading.clone(),
            spans,
            hit.characters.to_string(),
            hit.source_id.clone(),
            sha256_hex(hit.content.as_bytes()),
            u8::from(hit.full_doc.is_some()).to_string(),
        ],
    )
}

/// The lowercase hex sha256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn emit(
    out: &mut impl Write,
    qid: &str,
    item: &str,
    fields: &[String],
) -> io::Result<()> {
    write!(out, "{}\t{}", escape(qid), escape(item))?;
    for field in fields {
        write!(out, "\t{}", escape(field))?;
    }
    writeln!(out)
}

pub(crate) fn float(value: f64) -> String {
    // `{:?}` is Rust's shortest round-trip representation: parsing it back
    // yields the same bits, which is what the comparator needs.
    format!("{value:?}")
}

pub(crate) fn io_text(error: io::Error) -> String {
    format!("cannot write the dump: {error}")
}

/// Escape a field so a tab, newline or backslash survives the row layout.
pub(crate) fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            other => escaped.push(other),
        }
    }
    escaped
}
