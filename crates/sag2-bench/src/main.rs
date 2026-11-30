//! `sag2-bench` - offline benchmark harness for the SAG2 build path.
//!
//! ```text
//! sag2-bench build (--input <jsonl|dir> | --synthetic docs=N,words=M[,seed=S])
//!                 --output <dir> [--repeat N] [--profile <id>] [--chunk-chars N]
//!                 [--index-workers N] [--keep] [--format tsv|md]
//! ```
//!
//! Every repeat builds a fresh index with [`RebuildPolicy::Always`] into
//! `<output>/r<i>`.  Repeat 0 is warmup: it is printed but excluded from the
//! [`Summary`], which therefore needs at least one measured repeat.
//!
//! The deterministic quantities (`documents`, `chunks`, `freq_keys` and
//! `index_bytes`) are compared against the warmup.  `index_bytes` is included
//! because a rebuild that allocates different SQLite pages is exactly the
//! regression this gate exists to catch; when it drifts the message names the
//! quantity (`differs: index_bytes`).  Any difference prints
//! `DETERMINISM: MISMATCH` and exits `3`.  With a single repeat there is nothing
//! to compare, so the run prints `DETERMINISM: SKIPPED (needs >= 2 repeats)`
//! and the summary cells read `-`.
//!
//! Memory is reported as an absolute peak (`rss_peak_kib`, `VmHWM`) plus the
//! growth of that high-water mark during the repeat (`rss_hwm_growth_kib`).
//! `VmHWM` never decreases, so after the warmup the growth is legitimately `0`
//! whenever the repeat adds no new peak; compare `rss_peak_kib` across repeats.
//!
//! Exit codes: `0` success, `2` usage error, `3` runtime error.
//!
//! `query` reports per-query latency and the deterministic counts in
//! `SearchResult.trace`; `recall` scores qrels with `R@k`/`MRR@k`.  Both drive
//! the full search loop with `RankJudge`, a deterministic zero-token
//! measurement stub rather than a relevance model.
//!
//! `dump` prints the machine-readable query-result surface the differential
//! harness compares: ids, order, `f64` bits, the pruning decision and the
//! expansion records.  It runs no judge; see `dump.rs` for the row layout.

#![deny(missing_docs)]

mod context;
mod corpus;
mod dump;
mod metrics;
mod query;
mod recall;
mod search_dump;
mod stats;

use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use sag2::{CorpusIndex, IndexOptions, Profile, RebuildPolicy};

use corpus::Corpus;
use stats::{Summary, Timer};

/// The top-level usage text.
const USAGE: &str = "sag2-bench <command> [options]\n\n\
commands:\n  \
build  (--input <jsonl|dir> | --synthetic docs=N,words=M[,seed=S]) --output <dir> [options]\n  \
query  --index <path> --queries <tsv> [options]\n  \
dump   --index <path> --queries <tsv> [--limit N] [--max-hops 0|1]\n  \
search-dump --index <path> --queries <tsv> --judge parity [options]\n  \
recall --index <path> --qrels <tsv> [options]\n\n\
Run `sag2-bench <command> --help` for a command's options.";

/// The `build` usage text.
const BUILD_USAGE: &str =
    "sag2-bench build (--input <jsonl|dir> | --synthetic docs=N,words=M[,seed=S])\n\
                --output <dir> [--repeat N] [--profile <id>] [--chunk-chars N]\n\
                [--index-workers N] [--keep] [--force] [--source-dir <dir>]\n\
                [--format tsv|md]\n\n\
Each repeat builds into <output>/r<i> with RebuildPolicy::Always.  Repeat 0 is\n\
warmup: it is reported but excluded from the summary.  Defaults: --repeat 3,\n\
--profile sag2-zh-v1, --index-workers <available parallelism capped at 16>,\n\
--format tsv.  --force lets a build write into a database that is not a sag2\n\
index; without it such a file is refused.  --source-dir builds the contentless\n\
`source_dir` layout, reading each row's `path` from that tree (the JSONL corpus\n\
rows must carry `path`).  TSV lines starting with\n\
`#` are metadata; the body has the columns metric, repeat, value.\n\n\
Determinism compares documents, chunks, freq_keys and index_bytes against the\n\
warmup.  --repeat 1 has nothing to compare: it prints\n\
DETERMINISM: SKIPPED (needs >= 2 repeats) and `-` in every summary cell.\n\
Synthetic corpora draw from a fixed 2010-word vocabulary (2000 ASCII + 10 CJK),\n\
so freq_keys saturates at 2010 however large docs and words are.";

/// A failure that decides the process exit code.
pub(crate) enum Failure {
    /// A malformed command line (exit 2).
    Usage(String),
    /// A build or output failure (exit 3).
    Runtime(String),
}

fn main() -> ExitCode {
    sag2::init_logging();
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(message)) => {
            eprintln!("sag2-bench: {message}");
            ExitCode::from(2)
        }
        Err(Failure::Runtime(message)) => {
            eprintln!("sag2-bench: {message}");
            ExitCode::from(3)
        }
    }
}

fn dispatch() -> Result<(), Failure> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        return Err(Failure::Usage(USAGE.to_owned()));
    };
    match command.as_str() {
        "build" => build(&args[1..]),
        "query" => query::run(&args[1..]),
        "dump" => dump::run(&args[1..]),
        "search-dump" => search_dump::run(&args[1..]),
        "recall" => recall::run(&args[1..]),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(Failure::Usage(format!(
            "unknown command {other}\n\n{USAGE}"
        ))),
    }
}

/// Where the corpus comes from.
enum Input {
    /// A JSONL file or a directory of UTF-8 files.
    Path(PathBuf),
    /// A deterministic synthetic corpus.
    Synthetic {
        /// Documents to generate.
        docs: usize,
        /// Tokens per document.
        words: usize,
        /// Generator seed.
        seed: u64,
    },
}

/// The report layout, shared by every subcommand.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Format {
    /// Machine-parseable tab-separated values.
    Tsv,
    /// A small markdown table.
    Md,
}

/// A parsed `build` command line.
struct Config {
    input: Input,
    output: PathBuf,
    repeat: usize,
    profile: Profile,
    chunk_chars: usize,
    index_workers: usize,
    keep: bool,
    force: bool,
    /// Build the contentless `source_dir` layout against this tree.
    source_dir: Option<PathBuf>,
    format: Format,
}

/// The outcome of parsing `build` arguments.
enum Parsed {
    /// `--help` was given.
    Help,
    /// Run with this configuration.
    Build(Config),
}

/// One repeat's measurements.
struct Measurement {
    /// `warmup` for repeat 0, `r<i>` after that.
    repeat: String,
    wall_ms: f64,
    documents: usize,
    chunks: i64,
    freq_keys: usize,
    index_bytes: u64,
    rss_peak_kib: Option<u64>,
    rss_hwm_growth_kib: Option<u64>,
}

fn build(args: &[String]) -> Result<(), Failure> {
    match parse_build(args).map_err(Failure::Usage)? {
        Parsed::Help => {
            println!("{BUILD_USAGE}");
            Ok(())
        }
        Parsed::Build(config) => run_build(&config).map_err(Failure::Runtime),
    }
}

fn parse_build(args: &[String]) -> Result<Parsed, String> {
    let defaults = IndexOptions::default();
    let mut input: Option<Input> = None;
    let mut output: Option<PathBuf> = None;
    let mut repeat: Option<usize> = None;
    let mut profile: Option<Profile> = None;
    let mut chunk_chars: Option<usize> = None;
    let mut index_workers: Option<usize> = None;
    let mut keep = false;
    let mut force = false;
    let mut source_dir: Option<PathBuf> = None;
    let mut format: Option<Format> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--input" => {
                if input.is_some() {
                    return Err(format!(
                        "give exactly one of --input and --synthetic\n{BUILD_USAGE}"
                    ));
                }
                input = Some(Input::Path(PathBuf::from(value(
                    args,
                    &mut index,
                    "--input",
                    BUILD_USAGE,
                )?)));
            }
            "--synthetic" => {
                if input.is_some() {
                    return Err(format!(
                        "give exactly one of --input and --synthetic\n{BUILD_USAGE}"
                    ));
                }
                let text = value(args, &mut index, "--synthetic", BUILD_USAGE)?;
                input = Some(parse_synthetic(text)?);
            }
            "--output" => {
                let path = PathBuf::from(value(args, &mut index, "--output", BUILD_USAGE)?);
                set_once(&mut output, "--output", BUILD_USAGE, path)?;
            }
            "--repeat" => {
                let text = value(args, &mut index, "--repeat", BUILD_USAGE)?;
                let parsed: usize = text
                    .parse()
                    .map_err(|_| format!("--repeat: {text:?} is not a positive integer"))?;
                if parsed == 0 {
                    return Err("--repeat must be at least 1".to_owned());
                }
                set_once(&mut repeat, "--repeat", BUILD_USAGE, parsed)?;
            }
            "--profile" => {
                let text = value(args, &mut index, "--profile", BUILD_USAGE)?;
                let parsed = text
                    .parse::<Profile>()
                    .map_err(|error| format!("--profile: {error}"))?;
                set_once(&mut profile, "--profile", BUILD_USAGE, parsed)?;
            }
            "--chunk-chars" => {
                let text = value(args, &mut index, "--chunk-chars", BUILD_USAGE)?;
                let parsed: usize = text
                    .parse()
                    .map_err(|_| format!("--chunk-chars: {text:?} is not a positive integer"))?;
                // Same floor as the CLI and `chunking.py:66`.
                if parsed < sag2::MIN_CHUNK_CHARS {
                    return Err(format!(
                        "--chunk-chars must be at least {}",
                        sag2::MIN_CHUNK_CHARS
                    ));
                }
                set_once(&mut chunk_chars, "--chunk-chars", BUILD_USAGE, parsed)?;
            }
            "--index-workers" => {
                let text = value(args, &mut index, "--index-workers", BUILD_USAGE)?;
                let parsed: usize = text
                    .parse()
                    .map_err(|_| format!("--index-workers: {text:?} is not a positive integer"))?;
                if parsed == 0 {
                    return Err("--index-workers must be at least 1".to_owned());
                }
                set_once(&mut index_workers, "--index-workers", BUILD_USAGE, parsed)?;
            }
            "--keep" => keep = true,
            "--force" => force = true,
            "--source-dir" => {
                let path = PathBuf::from(value(args, &mut index, "--source-dir", BUILD_USAGE)?);
                set_once(&mut source_dir, "--source-dir", BUILD_USAGE, path)?;
            }
            "--format" => {
                let text = value(args, &mut index, "--format", BUILD_USAGE)?;
                let parsed = match text {
                    "tsv" => Format::Tsv,
                    "md" => Format::Md,
                    other => {
                        return Err(format!("--format: {other:?} is neither \"tsv\" nor \"md\""))
                    }
                };
                set_once(&mut format, "--format", BUILD_USAGE, parsed)?;
            }
            flag => return Err(format!("unknown argument {flag}\n{BUILD_USAGE}")),
        }
        index += 1;
    }
    let input =
        input.ok_or_else(|| format!("--input or --synthetic is required\n{BUILD_USAGE}"))?;
    let output = output.ok_or_else(|| format!("--output is required\n{BUILD_USAGE}"))?;
    Ok(Parsed::Build(Config {
        input,
        output,
        repeat: repeat.unwrap_or(3),
        profile: profile.unwrap_or(defaults.profile),
        chunk_chars: chunk_chars.unwrap_or(defaults.chunk_chars),
        index_workers: index_workers.unwrap_or(defaults.index_workers),
        keep,
        force,
        source_dir,
        format: format.unwrap_or(Format::Tsv),
    }))
}

/// Store `value` in `slot`, rejecting a second occurrence of `flag` so that a
/// repeated flag never silently wins over the first one.
pub(crate) fn set_once<T>(
    slot: &mut Option<T>,
    flag: &str,
    usage: &str,
    value: T,
) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("{flag} may be given only once\n{usage}"));
    }
    *slot = Some(value);
    Ok(())
}

/// The value of the flag at `args[index]`, advancing `index` past it.
pub(crate) fn value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
    usage: &str,
) -> Result<&'a str, String> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} needs a value\n{usage}"))
}

/// Parse `docs=N,words=M[,seed=S]`.
fn parse_synthetic(text: &str) -> Result<Input, String> {
    let mut docs = None;
    let mut words = None;
    let mut seed = 1u64;
    for part in text.split(',') {
        let Some((key, value)) = part.split_once('=') else {
            return Err(format!("--synthetic: {part:?} is not key=value"));
        };
        match key {
            "docs" => {
                docs = Some(value.parse().map_err(|_| {
                    format!("--synthetic: docs: {value:?} is not a positive integer")
                })?)
            }
            "words" => {
                words = Some(value.parse().map_err(|_| {
                    format!("--synthetic: words: {value:?} is not a positive integer")
                })?)
            }
            "seed" => {
                seed = value
                    .parse()
                    .map_err(|_| format!("--synthetic: seed: {value:?} is not an integer"))?
            }
            other => return Err(format!("--synthetic: unknown key {other:?}")),
        }
    }
    let docs = docs.ok_or_else(|| "--synthetic: docs=N is required".to_owned())?;
    let words = words.ok_or_else(|| "--synthetic: words=M is required".to_owned())?;
    if docs == 0 {
        return Err("--synthetic: docs must be at least 1".to_owned());
    }
    if words == 0 {
        return Err("--synthetic: words must be at least 1".to_owned());
    }
    Ok(Input::Synthetic { docs, words, seed })
}

fn run_build(config: &Config) -> Result<(), String> {
    let corpus = match &config.input {
        Input::Path(path) => Corpus::load(path)?,
        Input::Synthetic { docs, words, seed } => Corpus::synthetic(*docs, *words, *seed),
    };
    let documents = corpus.documents();
    let options = IndexOptions {
        chunk_chars: config.chunk_chars,
        index_workers: config.index_workers,
        profile: config.profile,
        rebuild: RebuildPolicy::Always,
        force: config.force,
        source_dir: config.source_dir.clone(),
        ..IndexOptions::default()
    };
    fs::create_dir_all(&config.output).map_err(|error| {
        format!(
            "cannot create output directory {}: {error}",
            config.output.display()
        )
    })?;
    let mut measurements = Vec::with_capacity(config.repeat);
    for repeat in 0..config.repeat {
        let directory = config.output.join(format!("r{repeat}"));
        if directory.exists() {
            fs::remove_dir_all(&directory)
                .map_err(|error| format!("cannot clear {}: {error}", directory.display()))?;
        }
        let index_path = directory.join("index.sqlite");
        // `VmHWM` is a monotonic high-water mark: comparing it before and after
        // the repeat gives the growth of that mark, and comparing two `VmHWM`
        // readings is meaningful because both are the same kind of number.
        let rss_before = stats::peak_rss_kib();
        let timer = Timer::start();
        let (opened, _outcome) = CorpusIndex::open(
            &index_path,
            &documents,
            &corpus.fingerprint,
            options.clone(),
        )
        .map_err(|error| format!("cannot build {}: {error}", index_path.display()))?;
        let wall_ms = timer.elapsed_ms();
        let rss_peak_kib = stats::peak_rss_kib();
        let statistics = opened.statistics();
        let chunks = statistics.total;
        let freq_keys = statistics.frequencies.len();
        // Release the query pool before sizing the directory: a live connection
        // can leave a journal behind and make the byte count depend on timing.
        drop(opened);
        let index_bytes = stats::dir_bytes(&directory);
        measurements.push(Measurement {
            repeat: if repeat == 0 {
                "warmup".to_owned()
            } else {
                format!("r{repeat}")
            },
            wall_ms,
            documents: documents.len(),
            chunks,
            freq_keys,
            index_bytes,
            rss_peak_kib,
            // `VmHWM` never decreases, so a repeat that sets no new peak -
            // typically every repeat after the warmup - reads 0 here.
            rss_hwm_growth_kib: match (rss_before, rss_peak_kib) {
                (Some(before), Some(peak)) => Some(peak.saturating_sub(before)),
                _ => None,
            },
        });
    }

    let kept = if config.keep {
        Some(keep_last_index(config)?)
    } else {
        None
    };
    let summary = Summary::new(
        measurements
            .iter()
            .filter(|measurement| measurement.repeat != "warmup")
            .map(|measurement| measurement.wall_ms)
            .collect(),
    );
    match config.format {
        Format::Tsv => print_tsv(config, &corpus.fingerprint, &measurements, summary.as_ref()),
        Format::Md => print_md(config, &corpus.fingerprint, &measurements, summary.as_ref()),
    }
    if let Some(path) = &kept {
        eprintln!("index: {}", path.display());
    }

    // The warmup is the reference sample, so the number of compared samples is
    // one less than the number of repeats.
    let samples = measurements.len().saturating_sub(1);
    if samples == 0 {
        eprintln!("DETERMINISM: SKIPPED (needs >= 2 repeats)");
        return Ok(());
    }
    let mismatches = mismatches(&measurements);
    if !mismatches.is_empty() {
        eprintln!("DETERMINISM: MISMATCH");
        for mismatch in &mismatches {
            eprintln!("  {mismatch}");
        }
        return Err("the build measurements differ from the warmup".to_owned());
    }
    if let Some(first) = measurements.first() {
        eprintln!(
            "DETERMINISM: OK (samples compared: {samples}; documents={} chunks={} freq_keys={} index_bytes={})",
            first.documents, first.chunks, first.freq_keys, first.index_bytes
        );
    }
    Ok(())
}

/// Rename the last repeat's directory to `<output>/index` and return the index
/// file path kept there.
fn keep_last_index(config: &Config) -> Result<PathBuf, String> {
    let kept = config.output.join("index");
    if kept.exists() {
        fs::remove_dir_all(&kept)
            .map_err(|error| format!("cannot clear {}: {error}", kept.display()))?;
    }
    let last = config.output.join(format!("r{}", config.repeat - 1));
    fs::rename(&last, &kept).map_err(|error| format!("cannot keep {}: {error}", last.display()))?;
    Ok(kept.join("index.sqlite"))
}

/// The deterministic quantities that must not differ between repeats.
///
/// `index_bytes` is compared deliberately: plan invariant 3 makes index bytes
/// assertable, and a rebuild that allocates different SQLite pages is exactly
/// the regression this gate exists to catch.  SQLite page allocation is not
/// guaranteed to be identical across arbitrary runs, so every message names the
/// quantity that drifted (`differs: index_bytes`), letting an operator tell a
/// real build change from page-allocation noise.
fn mismatches(measurements: &[Measurement]) -> Vec<String> {
    let Some(first) = measurements.first() else {
        return Vec::new();
    };
    let mut mismatches = Vec::new();
    for measurement in &measurements[1..] {
        if measurement.documents != first.documents {
            mismatches.push(format!(
                "{}: documents {} != {} (differs: documents)",
                measurement.repeat, measurement.documents, first.documents
            ));
        }
        if measurement.chunks != first.chunks {
            mismatches.push(format!(
                "{}: chunks {} != {} (differs: chunks)",
                measurement.repeat, measurement.chunks, first.chunks
            ));
        }
        if measurement.freq_keys != first.freq_keys {
            mismatches.push(format!(
                "{}: freq_keys {} != {} (differs: freq_keys)",
                measurement.repeat, measurement.freq_keys, first.freq_keys
            ));
        }
        if measurement.index_bytes != first.index_bytes {
            mismatches.push(format!(
                "{}: index_bytes {} != {} (differs: index_bytes)",
                measurement.repeat, measurement.index_bytes, first.index_bytes
            ));
        }
    }
    mismatches
}

fn describe(input: &Input) -> String {
    match input {
        Input::Path(path) => format!("path {}", path.display()),
        Input::Synthetic { docs, words, seed } => {
            format!("synthetic docs={docs} words={words} seed={seed}")
        }
    }
}

fn optional(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

/// Format one summary cell, or `-` when no repeat was measured: a summary of
/// nothing is not a 0 ms build.
fn summary_cell(summary: Option<&Summary>, pick: impl Fn(&Summary) -> f64) -> String {
    summary.map_or_else(|| "-".to_owned(), |summary| format!("{:.3}", pick(summary)))
}

/// The sample count cell, or `-` when there is no sample.
fn summary_count(summary: Option<&Summary>) -> String {
    summary.map_or_else(|| "-".to_owned(), |summary| summary.n.to_string())
}

fn print_tsv(
    config: &Config,
    fingerprint: &str,
    measurements: &[Measurement],
    summary: Option<&Summary>,
) {
    println!("# sag2-bench build");
    println!("# corpus: {}", describe(&config.input));
    println!("# fingerprint: {fingerprint}");
    println!("# profile: {}", config.profile);
    println!("# chunk_chars: {}", config.chunk_chars);
    println!("# index_workers: {}", config.index_workers);
    println!("# repeat: {}", config.repeat);
    println!("metric\trepeat\tvalue");
    for measurement in measurements {
        let repeat = &measurement.repeat;
        println!("wall_ms\t{repeat}\t{:.3}", measurement.wall_ms);
        println!("documents\t{repeat}\t{}", measurement.documents);
        println!("chunks\t{repeat}\t{}", measurement.chunks);
        println!("freq_keys\t{repeat}\t{}", measurement.freq_keys);
        println!("index_bytes\t{repeat}\t{}", measurement.index_bytes);
        println!(
            "rss_peak_kib\t{repeat}\t{}",
            optional(measurement.rss_peak_kib)
        );
        println!(
            "rss_hwm_growth_kib\t{repeat}\t{}",
            optional(measurement.rss_hwm_growth_kib)
        );
    }
    println!("wall_ms\tsummary_n\t{}", summary_count(summary));
    println!("wall_ms\tsummary_min\t{}", summary_cell(summary, |s| s.min));
    println!(
        "wall_ms\tsummary_median\t{}",
        summary_cell(summary, |s| s.median)
    );
    println!("wall_ms\tsummary_max\t{}", summary_cell(summary, |s| s.max));
    println!(
        "wall_ms\tsummary_mean\t{}",
        summary_cell(summary, |s| s.mean)
    );
}

fn print_md(
    config: &Config,
    fingerprint: &str,
    measurements: &[Measurement],
    summary: Option<&Summary>,
) {
    println!("# sag2-bench build");
    println!();
    println!("- corpus: {}", describe(&config.input));
    println!("- fingerprint: {fingerprint}");
    println!("- profile: {}", config.profile);
    println!("- chunk_chars: {}", config.chunk_chars);
    println!("- index_workers: {}", config.index_workers);
    println!("- repeat: {}", config.repeat);
    println!();
    println!(
        "| repeat | wall_ms | documents | chunks | freq_keys | index_bytes | rss_peak_kib | rss_hwm_growth_kib |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|");
    for measurement in measurements {
        println!(
            "| {} | {:.3} | {} | {} | {} | {} | {} | {} |",
            measurement.repeat,
            measurement.wall_ms,
            measurement.documents,
            measurement.chunks,
            measurement.freq_keys,
            measurement.index_bytes,
            optional(measurement.rss_peak_kib),
            optional(measurement.rss_hwm_growth_kib)
        );
    }
    println!();
    println!("## wall_ms summary");
    println!();
    println!("| n | min | median | max | mean |");
    println!("|---:|---:|---:|---:|---:|");
    println!(
        "| {} | {} | {} | {} | {} |",
        summary_count(summary),
        summary_cell(summary, |s| s.min),
        summary_cell(summary, |s| s.median),
        summary_cell(summary, |s| s.max),
        summary_cell(summary, |s| s.mean)
    );
}

#[cfg(test)]
mod tests {
    use super::{mismatches, parse_build, Measurement, Parsed};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|argument| (*argument).to_owned()).collect()
    }

    fn measurement(repeat: &str, index_bytes: u64) -> Measurement {
        Measurement {
            repeat: repeat.to_owned(),
            wall_ms: 1.0,
            documents: 1,
            chunks: 1,
            freq_keys: 1,
            index_bytes,
            rss_peak_kib: None,
            rss_hwm_growth_kib: None,
        }
    }

    #[test]
    fn force_is_parsed_into_the_build_config() {
        let Parsed::Build(config) = parse_build(&args(&[
            "--synthetic",
            "docs=1,words=1",
            "--output",
            "a",
            "--force",
        ]))
        .expect("a valid build line") else {
            panic!("--help was not given");
        };
        assert!(config.force, "--force must reach IndexOptions::force");
        let Parsed::Build(default) =
            parse_build(&args(&["--synthetic", "docs=1,words=1", "--output", "a"]))
                .expect("a valid build line")
        else {
            panic!("--help was not given");
        };
        assert!(!default.force, "the default refuses a foreign database");
    }

    #[test]
    fn a_chunk_target_below_two_is_a_usage_error() {
        // `chunking.py:66`: no grouping exists below two characters.  The
        // bench answers it as a usage error (exit 2), never as a panic.
        let Err(error) = parse_build(&args(&[
            "--synthetic",
            "docs=1,words=1",
            "--output",
            "a",
            "--chunk-chars",
            "1",
        ])) else {
            panic!("a target below two must be rejected");
        };
        assert!(
            error.contains("--chunk-chars must be at least 2"),
            "{error}"
        );
    }

    #[test]
    fn repeated_output_is_rejected() {
        let Err(error) = parse_build(&args(&[
            "--synthetic",
            "docs=1,words=1",
            "--output",
            "a",
            "--output",
            "b",
        ])) else {
            panic!("a repeated --output must not silently win");
        };
        assert!(error.contains("--output may be given only once"), "{error}");
    }

    #[test]
    fn repeated_value_flags_are_rejected() {
        for flag in [
            "--repeat",
            "--chunk-chars",
            "--index-workers",
            "--format",
            "--profile",
        ] {
            let value = match flag {
                "--format" => "tsv",
                "--profile" => "sag2-zh-v1",
                // Below two is rejected on its own, before the duplicate check.
                "--chunk-chars" => "2",
                _ => "1",
            };
            let Err(error) = parse_build(&args(&[
                "--synthetic",
                "docs=1,words=1",
                "--output",
                "a",
                flag,
                value,
                flag,
                value,
            ])) else {
                panic!("a repeated value flag must be rejected");
            };
            assert!(
                error.contains(&format!("{flag} may be given only once")),
                "{flag}: {error}"
            );
        }
    }

    #[test]
    fn index_byte_drift_is_a_mismatch() {
        let mismatches = mismatches(&[measurement("warmup", 376_832), measurement("r1", 380_928)]);
        assert_eq!(mismatches.len(), 1, "{mismatches:?}");
        assert!(
            mismatches[0].contains("differs: index_bytes"),
            "{mismatches:?}"
        );
    }

    #[test]
    fn equal_index_bytes_are_not_a_mismatch() {
        assert!(
            mismatches(&[measurement("warmup", 376_832), measurement("r1", 376_832),]).is_empty()
        );
    }
}
