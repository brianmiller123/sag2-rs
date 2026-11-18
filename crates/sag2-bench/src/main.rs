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
//! [`Summary`].  The deterministic counts (`documents`, `chunks`, `freq_keys`)
//! are compared across repeats - a difference is a bench bug, so the run prints
//! `DETERMINISM: MISMATCH` and exits `3`.
//!
//! Exit codes: `0` success, `2` usage error, `3` runtime error.
//!
//! `query` and `recall` are not implemented yet; they exit `2`.

#![deny(missing_docs)]

mod corpus;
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
query  (not implemented yet)\n  \
recall (not implemented yet)\n\n\
Run `sag2-bench <command> --help` for a command's options.";

/// The `build` usage text.
const BUILD_USAGE: &str =
    "sag2-bench build (--input <jsonl|dir> | --synthetic docs=N,words=M[,seed=S])\n\
                --output <dir> [--repeat N] [--profile <id>] [--chunk-chars N]\n\
                [--index-workers N] [--keep] [--format tsv|md]\n\n\
Each repeat builds into <output>/r<i> with RebuildPolicy::Always.  Repeat 0 is\n\
warmup: it is reported but excluded from the summary.  Defaults: --repeat 3,\n\
--profile sag2-zh-v1, --index-workers 1, --format tsv.  TSV lines starting with\n\
`#` are metadata; the body has the columns metric, repeat, value.";

/// A failure that decides the process exit code.
enum Failure {
    /// A malformed command line (exit 2).
    Usage(String),
    /// A build or output failure (exit 3).
    Runtime(String),
}

fn main() -> ExitCode {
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
        "query" | "recall" => Err(Failure::Usage(format!(
            "{command} is not implemented yet\n\n{USAGE}"
        ))),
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

/// The report layout.
#[derive(Clone, Copy)]
enum Format {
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
    rss_delta_kib: Option<u64>,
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
    let mut repeat = 3usize;
    let mut profile = defaults.profile;
    let mut chunk_chars = defaults.chunk_chars;
    let mut index_workers = 1usize;
    let mut keep = false;
    let mut format = Format::Tsv;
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
                    args, &mut index, "--input",
                )?)));
            }
            "--synthetic" => {
                if input.is_some() {
                    return Err(format!(
                        "give exactly one of --input and --synthetic\n{BUILD_USAGE}"
                    ));
                }
                let text = value(args, &mut index, "--synthetic")?;
                input = Some(parse_synthetic(text)?);
            }
            "--output" => {
                output = Some(PathBuf::from(value(args, &mut index, "--output")?));
            }
            "--repeat" => {
                let text = value(args, &mut index, "--repeat")?;
                repeat = text
                    .parse()
                    .map_err(|_| format!("--repeat: {text:?} is not a positive integer"))?;
                if repeat == 0 {
                    return Err("--repeat must be at least 1".to_owned());
                }
            }
            "--profile" => {
                let text = value(args, &mut index, "--profile")?;
                profile = text
                    .parse::<Profile>()
                    .map_err(|error| format!("--profile: {error}"))?;
            }
            "--chunk-chars" => {
                let text = value(args, &mut index, "--chunk-chars")?;
                chunk_chars = text
                    .parse()
                    .map_err(|_| format!("--chunk-chars: {text:?} is not a positive integer"))?;
                if chunk_chars == 0 {
                    return Err("--chunk-chars must be at least 1".to_owned());
                }
            }
            "--index-workers" => {
                let text = value(args, &mut index, "--index-workers")?;
                index_workers = text
                    .parse()
                    .map_err(|_| format!("--index-workers: {text:?} is not a positive integer"))?;
                if index_workers == 0 {
                    return Err("--index-workers must be at least 1".to_owned());
                }
            }
            "--keep" => keep = true,
            "--format" => {
                let text = value(args, &mut index, "--format")?;
                format = match text {
                    "tsv" => Format::Tsv,
                    "md" => Format::Md,
                    other => {
                        return Err(format!("--format: {other:?} is neither \"tsv\" nor \"md\""))
                    }
                };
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
        repeat,
        profile,
        chunk_chars,
        index_workers,
        keep,
        format,
    }))
}

/// The value of the flag at `args[index]`, advancing `index` past it.
fn value<'a>(args: &'a [String], index: &mut usize, flag: &str) -> Result<&'a str, String> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} needs a value\n{BUILD_USAGE}"))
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
        let rss_before = stats::read_rss_kib();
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
            rss_delta_kib: match (rss_before, rss_peak_kib) {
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
        Format::Tsv => print_tsv(config, &corpus.fingerprint, &measurements, &summary),
        Format::Md => print_md(config, &corpus.fingerprint, &measurements, &summary),
    }
    if let Some(path) = &kept {
        eprintln!("index: {}", path.display());
    }

    let mismatches = mismatches(&measurements);
    if !mismatches.is_empty() {
        eprintln!("DETERMINISM: MISMATCH");
        for mismatch in &mismatches {
            eprintln!("  {mismatch}");
        }
        return Err(format!(
            "the build counts differ across {} repeats",
            measurements.len()
        ));
    }
    if let Some(first) = measurements.first() {
        eprintln!(
            "DETERMINISM: OK ({} repeats, documents={} chunks={} freq_keys={})",
            measurements.len(),
            first.documents,
            first.chunks,
            first.freq_keys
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

fn mismatches(measurements: &[Measurement]) -> Vec<String> {
    let Some(first) = measurements.first() else {
        return Vec::new();
    };
    let mut mismatches = Vec::new();
    for measurement in &measurements[1..] {
        if measurement.documents != first.documents {
            mismatches.push(format!(
                "{}: documents {} != {}",
                measurement.repeat, measurement.documents, first.documents
            ));
        }
        if measurement.chunks != first.chunks {
            mismatches.push(format!(
                "{}: chunks {} != {}",
                measurement.repeat, measurement.chunks, first.chunks
            ));
        }
        if measurement.freq_keys != first.freq_keys {
            mismatches.push(format!(
                "{}: freq_keys {} != {}",
                measurement.repeat, measurement.freq_keys, first.freq_keys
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

fn print_tsv(config: &Config, fingerprint: &str, measurements: &[Measurement], summary: &Summary) {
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
            "rss_delta_kib\t{repeat}\t{}",
            optional(measurement.rss_delta_kib)
        );
    }
    println!("wall_ms\tsummary_n\t{}", summary.n);
    println!("wall_ms\tsummary_min\t{:.3}", summary.min);
    println!("wall_ms\tsummary_median\t{:.3}", summary.median);
    println!("wall_ms\tsummary_max\t{:.3}", summary.max);
    println!("wall_ms\tsummary_mean\t{:.3}", summary.mean);
}

fn print_md(config: &Config, fingerprint: &str, measurements: &[Measurement], summary: &Summary) {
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
        "| repeat | wall_ms | documents | chunks | freq_keys | index_bytes | rss_peak_kib | rss_delta_kib |"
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
            optional(measurement.rss_delta_kib)
        );
    }
    println!();
    println!("## wall_ms summary");
    println!();
    println!("| n | min | median | max | mean |");
    println!("|---:|---:|---:|---:|---:|");
    println!(
        "| {} | {:.3} | {:.3} | {:.3} | {:.3} |",
        summary.n, summary.min, summary.median, summary.max, summary.mean
    );
}
