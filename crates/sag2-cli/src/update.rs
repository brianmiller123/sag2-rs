//! `sag2-cli update`: apply a directory delta to an opt-in incremental index.
//!
//! ```text
//! sag2-cli update --index <path> --input <dir> [--profile <id>]
//!                 [--dict-dir <path>] [--chunk-chars <n>] [--index-workers <n>]
//!                 [--chunk-profile <spec>]
//! ```
//!
//! The index must have been built by `sag2-cli build --incremental`, which
//! creates the contentless layout with `contentless_delete=1` and a
//! `source_files` path map.  The update compares the tree's
//! `relpath\0sha256` set with `source_files`, deletes vanished documents,
//! re-chunks changed ones under their existing ids, inserts new ones above the
//! current maximum, and recomputes `index_statistics` and the corpus
//! signature, all in one transaction.
//!
//! The walk is the unfiltered one (`build --input <dir>` without
//! `--walk-policy`), and every file must be readable UTF-8: an incremental
//! index has no skipped-file fingerprint marker, so `update` refuses a tree
//! with such a file instead of silently dropping it.  An index built with
//! `--walk-policy` or `--skip-invalid` is therefore not updatable in place;
//! rebuild it with `build --incremental` first.

use std::path::PathBuf;
use std::process::ExitCode;

use sag2::{ChunkProfile, DictionaryAnalysis, IndexOptions, Profile, RebuildPolicy};

use crate::options;

/// The usage line for this command.
pub const USAGE: &str = "sag2-cli update --index <path> --input <dir> \
[--profile sag2-zh-v1|multilingual-v1-<lang>] [--dict-dir <path>] \
[--chunk-chars <n>] [--index-workers <n>] [--chunk-profile <spec>]\n\n\
--index names an index built by `build --incremental`: the opt-in contentless \
layout with contentless_delete=1 and a source_files path map.  The update \
reads every file below --input, compares its sha256 with source_files (a \
vanished path is deleted, a changed file is re-chunked under its existing \
document id, an unchanged file is skipped, and a new file is allocated above \
the current maximum id), then rewrites index_statistics and the corpus \
signature in one transaction.  A failed update rolls back and leaves the \
previous index intact.  --chunk-chars, --profile and --chunk-profile must be \
the ones the index was built with; the profile and chunk profile default to the \
values the index records, and a mismatch is refused, naming the stored and \
requested values.  --chunk-profile accepts the same spec as `build` (a \
comma-separated list of tables, formulas, bounded and resources, or structured \
and all); pass it only when the index's signature cannot supply the layout.  \
The walk is the unfiltered directory walk of `build --input <dir>` without \
--walk-policy, and every input must be valid UTF-8; an index built with \
--walk-policy or --skip-invalid must be rebuilt instead.  The index's corpus \
fingerprint is re-derived from the tree, so a later `build --incremental` over \
the same tree reuses the updated artifact.  Opening a contentless index to \
search still needs --source-dir.";

/// Run `update`.  Errors are returned as text; the caller prints them and
/// exits with code 3.
pub fn run(args: &[String]) -> Result<ExitCode, String> {
    let mut index: Option<PathBuf> = None;
    let mut input: Option<PathBuf> = None;
    let mut profile: Option<Profile> = None;
    let mut dictionary_dir: Option<PathBuf> = None;
    let mut chunk_chars = sag2::IndexOptions::default().chunk_chars;
    let mut index_workers = sag2::IndexOptions::default().index_workers;
    let mut chunk_profile: Option<ChunkProfile> = None;
    let mut position = 0;
    while position < args.len() {
        match args[position].as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            "--index" => {
                index = Some(PathBuf::from(options::value(
                    args,
                    &mut position,
                    "--index",
                    USAGE,
                )?))
            }
            "--input" => {
                input = Some(PathBuf::from(options::value(
                    args,
                    &mut position,
                    "--input",
                    USAGE,
                )?))
            }
            "--profile" => {
                let text = options::value(args, &mut position, "--profile", USAGE)?;
                profile =
                    Some(text.parse().map_err(|error: sag2_core::UnknownProfile| {
                        format!("--profile: {error}")
                    })?);
            }
            "--dict-dir" => {
                dictionary_dir = Some(PathBuf::from(options::value(
                    args,
                    &mut position,
                    "--dict-dir",
                    USAGE,
                )?))
            }
            "--chunk-chars" => {
                let text = options::value(args, &mut position, "--chunk-chars", USAGE)?;
                chunk_chars = text
                    .parse()
                    .map_err(|_| format!("--chunk-chars: {text:?} is not a positive integer"))?;
                if chunk_chars < sag2_core::MIN_CHUNK_CHARS {
                    return Err(format!(
                        "--chunk-chars must be at least {} (the reference rejects a smaller \
                         chunk target with ValueError)",
                        sag2_core::MIN_CHUNK_CHARS
                    ));
                }
            }
            "--index-workers" => {
                let text = options::value(args, &mut position, "--index-workers", USAGE)?;
                index_workers = text
                    .parse()
                    .map_err(|_| format!("--index-workers: {text:?} is not a positive integer"))?;
                if index_workers < 1 {
                    return Err("--index-workers must be at least 1".to_owned());
                }
            }
            "--chunk-profile" => {
                let text = options::value(args, &mut position, "--chunk-profile", USAGE)?;
                chunk_profile = Some(crate::build::parse_chunk_profile(&text)?);
            }
            flag => return Err(format!("unknown argument {flag}\n{USAGE}")),
        }
        position += 1;
    }
    let index = index.ok_or_else(|| format!("--index is required\n{USAGE}"))?;
    let input = input.ok_or_else(|| format!("--input is required\n{USAGE}"))?;
    if !input.is_dir() {
        return Err(format!(
            "--input {} is not a directory; an incremental update needs the source tree stored \
             in source_files\n{USAGE}",
            input.display()
        ));
    }
    // The profile and chunk layout the index records are the defaults: the
    // update must reproduce the token stream and chunk boundaries the rows were
    // built with.  An explicit flag is passed through and checked by the
    // update's provenance preflight, which names the stored and requested
    // values on a mismatch.
    let existing = if profile.is_none() || chunk_profile.is_none() {
        Some(
            sag2_index::inspect(&index)
                .map_err(|error| format!("cannot inspect {}: {error}", index.display()))?,
        )
    } else {
        None
    };
    let profile = match profile {
        Some(profile) => profile,
        None => {
            let existing = existing.as_ref().expect("inspected above");
            sag2_index::recorded_profile(existing)
                .map_err(|error| format!("cannot read {}: {error}", index.display()))?
        }
    };
    let chunk_profile = match chunk_profile {
        Some(chunk_profile) => chunk_profile,
        None => {
            let signature = existing
                .as_ref()
                .and_then(|existing| existing.signature.as_deref())
                .ok_or_else(|| {
                    format!(
                        "cannot read the chunk profile recorded in {}; pass --chunk-profile \
                         with the value the index was built with",
                        index.display()
                    )
                })?;
            sag2::chunk_profile_from_signature(signature).ok_or_else(|| {
                format!(
                    "cannot read the chunk profile recorded in {}; pass --chunk-profile with \
                     the value the index was built with",
                    index.display()
                )
            })?
        }
    };
    let dictionary_dir = options::dictionary_dir(profile, dictionary_dir);
    let dictionary = DictionaryAnalysis::resolve(profile, dictionary_dir.as_deref())
        .map_err(|error| format!("cannot resolve the dictionary for {profile}: {error}"))?;
    let update_options = IndexOptions {
        chunk_chars,
        index_workers,
        source_dir: Some(input.clone()),
        profile,
        chunk_profile,
        dictionary_dir,
        incremental: true,
        rebuild: RebuildPolicy::OnCorpusChange,
        force: false,
    };
    let report = sag2_index::update_from_directory(
        &index,
        &input,
        None,
        &update_options,
        &sag2_index::RUNTIME_VERSIONS,
        dictionary.as_ref(),
    )
    .map_err(|error| format!("cannot update {}: {error}", index.display()))?;

    println!("index:       {}", index.display());
    println!("profile:     {profile}");
    println!("fingerprint: {}", report.fingerprint);
    println!("documents:   {}", report.documents);
    println!("chunks:      {}", report.statistics.total);
    println!("added:       {}", report.added);
    println!("updated:     {}", report.updated);
    println!("removed:     {}", report.removed);
    println!("unchanged:   {}", report.unchanged);
    Ok(ExitCode::SUCCESS)
}
