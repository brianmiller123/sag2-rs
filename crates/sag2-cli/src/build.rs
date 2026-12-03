//! `sag2-cli build`: turn a corpus into a SAG2 index.
//!
//! ```text
//! sag2-cli build --input <jsonl|dir> --output <index> [--profile <id>]
//!                [--dict-dir <path>] [--chunk-chars <n>] [--index-workers <n>]
//!                [--force] [--swap] [--walk-policy] [--skip-invalid]
//! ```
//!
//! `--skip-invalid` is the opt-in per-file failure isolation for a directory
//! input: a file that cannot be read or decoded as UTF-8 is reported on
//! stderr, left out of the corpus and recorded in the fingerprint, and the
//! rest is indexed.  Without it the first such file fails the build (exit 3).
//! The exit status is still 0 only when the index committed.

use std::path::PathBuf;
use std::process::ExitCode;

use sag2::{CorpusIndex, IndexOptions, Profile, RebuildPolicy};

use crate::corpus::Corpus;
use crate::options;

/// The usage line for this command.
pub const USAGE: &str = "sag2-cli build --input <jsonl|dir> --output <index> \
[--profile sag2-zh-v1|multilingual-v1-<lang>] [--dict-dir <path>] [--chunk-chars <n>] \
[--index-workers <n>] [--force] [--swap] [--walk-policy] [--skip-invalid] [--incremental]\n\n\
--index-workers defaults to the machine's available parallelism, capped at 16.  It \
changes build throughput only, never the inserted rows.  --force lets the build add \
the sag2 tables to an existing SQLite database that is not a sag2 index (a mistyped \
--output).  Without it such a file is refused and left byte for byte untouched.  \
--swap builds the index at a .<name>.tmp-<pid>-<n> sibling and renames it over \
--output, so a concurrent reader never sees a half-written index: an open handle \
keeps serving the old corpus, and a new open sees the new one.  A failed build \
leaves the existing index untouched and removes the temporary (a killed process may \
leave the temporary behind; it is safe to delete).  Replacing a file that other \
processes hold open is POSIX-only: on Windows such a swap fails with the old index \
left in place.  --walk-policy applies the directory-input selector to a directory \
--input: dot-directories are skipped at any depth, only known Markdown/text/code/\
config extensions are kept, and .gitignore/.sagignore files apply without a .git \
directory, with an unreadable or malformed rule file failing the build.  It is \
refused for a JSONL --input; without it the walker is unchanged.  --skip-invalid \
also applies to a directory --input: a file that cannot be read or is not valid \
UTF-8 is reported on stderr with a count, left out of the corpus and recorded in \
the fingerprint, and the remaining files are indexed.  Without it the first such \
file fails the build.  It is refused for a JSONL --input, and an empty or \
otherwise invalid document still fails the build.  --incremental builds the opt-in \
incremental layout for a directory --input: the contentless `source_files` path \
map plus `chunk_fts` with `contentless_delete=1`, which `sag2-cli update` can \
then patch document by document.  It is refused for a JSONL input and cannot be \
combined with --walk-policy or --skip-invalid (the update re-walks the tree \
unfiltered and needs every file readable).  The artifact's metadata.signature is \
the same one a default build of the same tree writes, so the two layouts read \
back identically; reads of this contentless index need --source-dir.";

/// Run `build`.  Errors are returned as text; the caller prints them and exits
/// with code 3, so a bad argument or a refused build never panics.
pub fn run(args: &[String]) -> Result<ExitCode, String> {
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut profile = Profile::Sag2ZhV1;
    let mut dictionary_dir: Option<PathBuf> = None;
    let mut chunk_chars = sag2::IndexOptions::default().chunk_chars;
    let mut index_workers = sag2::IndexOptions::default().index_workers;
    let mut force = false;
    let mut swap = false;
    let mut walk_policy = false;
    let mut skip_invalid = false;
    let mut incremental = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            "--input" => {
                input = Some(PathBuf::from(options::value(
                    args, &mut index, "--input", USAGE,
                )?))
            }
            "--output" => {
                output = Some(PathBuf::from(options::value(
                    args, &mut index, "--output", USAGE,
                )?))
            }
            "--profile" => {
                let text = options::value(args, &mut index, "--profile", USAGE)?;
                profile = text
                    .parse()
                    .map_err(|error: sag2_core::UnknownProfile| format!("--profile: {error}"))?;
            }
            "--dict-dir" => {
                dictionary_dir = Some(PathBuf::from(options::value(
                    args,
                    &mut index,
                    "--dict-dir",
                    USAGE,
                )?))
            }
            "--chunk-chars" => {
                let text = options::value(args, &mut index, "--chunk-chars", USAGE)?;
                chunk_chars = text
                    .parse()
                    .map_err(|_| format!("--chunk-chars: {text:?} is not a positive integer"))?;
                // `chunking.py:66`: below two characters there is no valid
                // grouping.  Rejecting here keeps the panic out of the library
                // path and reports it as the documented usage failure (exit 3).
                if chunk_chars < sag2_core::MIN_CHUNK_CHARS {
                    return Err(format!(
                        "--chunk-chars must be at least {} (the reference rejects a smaller \
                         chunk target with ValueError)",
                        sag2_core::MIN_CHUNK_CHARS
                    ));
                }
            }
            "--index-workers" => {
                let text = options::value(args, &mut index, "--index-workers", USAGE)?;
                index_workers = text
                    .parse()
                    .map_err(|_| format!("--index-workers: {text:?} is not a positive integer"))?;
                if index_workers < 1 {
                    return Err("--index-workers must be at least 1".to_owned());
                }
            }
            "--force" => force = true,
            "--swap" => swap = true,
            "--walk-policy" => walk_policy = true,
            "--skip-invalid" => skip_invalid = true,
            "--incremental" => incremental = true,
            flag => return Err(format!("unknown argument {flag}\n{USAGE}")),
        }
        index += 1;
    }
    let input = input.ok_or_else(|| format!("--input is required\n{USAGE}"))?;
    let output = output.ok_or_else(|| format!("--output is required\n{USAGE}"))?;
    if walk_policy && input.is_file() {
        return Err(format!(
            "--walk-policy needs a directory --input; {} is not a directory\n{USAGE}",
            input.display()
        ));
    }
    if skip_invalid && input.is_file() {
        return Err(format!(
            "--skip-invalid needs a directory --input; {} is not a directory\n{USAGE}",
            input.display()
        ));
    }
    if incremental && input.is_file() {
        return Err(format!(
            "--incremental needs a directory --input; {} is not a directory\n{USAGE}",
            input.display()
        ));
    }
    if incremental && skip_invalid {
        return Err(format!(
            "--incremental and --skip-invalid cannot be combined: an incremental index records \
             a path map `update` compares against the whole tree, and a skipped input has no \
             digest to compare.  Fix or remove the unreadable file, or build without \
             --incremental\n{USAGE}"
        ));
    }
    if incremental && walk_policy {
        return Err(format!(
            "--incremental and --walk-policy cannot be combined: `update` re-walks the tree \
             unfiltered, so the filtered-out files would be added on the first update.  Build \
             without --walk-policy to use incremental mode\n{USAGE}"
        ));
    }

    let policy = walk_policy.then(sag2_index::walk::WalkPolicy::text);
    let corpus = if skip_invalid {
        Corpus::load_skipping(&input, policy.as_ref())?
    } else {
        Corpus::load_with(&input, policy.as_ref())?
    };
    // The issue report goes to stderr before the build: the build result then
    // determines the exit status (0 only when the transaction committed), and
    // a build failure still leaves the skipped inputs visible above its error.
    for issue in &corpus.issues {
        eprintln!("warning: skipped {issue}");
    }
    if !corpus.issues.is_empty() {
        eprintln!("warning: {} input file(s) skipped", corpus.issues.len());
    }
    let documents = corpus.documents();
    let options = IndexOptions {
        chunk_chars,
        index_workers,
        // The incremental layout is the contentless one: `source_files` and
        // `contentless_delete=1` are what `update` needs, so the build reads
        // the tree itself instead of storing the loaded text.
        source_dir: incremental.then(|| input.clone()),
        profile,
        dictionary_dir: options::dictionary_dir(profile, dictionary_dir),
        incremental,
        rebuild: RebuildPolicy::OnCorpusChange,
        force,
        ..IndexOptions::default()
    };
    let (opened, outcome) = if swap {
        CorpusIndex::open_swap(&output, &documents, &corpus.fingerprint, options)
    } else {
        CorpusIndex::open(&output, &documents, &corpus.fingerprint, options)
    }
    .map_err(|error| format!("cannot build {}: {error}", output.display()))?;

    println!("index:       {}", opened.path().display());
    println!("profile:     {}", opened.profile());
    if incremental {
        println!("incremental: true");
    }
    println!("fingerprint: {}", corpus.fingerprint);
    println!("documents:   {}", documents.len());
    println!("chunks:      {}", opened.statistics().total);
    println!("action:      {:?}", outcome.action);
    if let Some(reason) = outcome.rebuilt {
        println!("rebuilt:     {reason:?}");
    }
    Ok(ExitCode::SUCCESS)
}
