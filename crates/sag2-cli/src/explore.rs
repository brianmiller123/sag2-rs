//! `sag2-cli explore`: related documents for one indexed document.
//!
//! ```text
//! sag2-cli explore --index <path> --document <id> [--limit <n>]
//!                  [--source-dir <dir>] [--dict-dir <path>]
//! ```
//!
//! The graph is computed on demand from the index's own tokeniser and the
//! sha256-verified source tree (or the stored full document of a materialised
//! index); the default index is never written.  Profiles are cached in a
//! `<index>.explore.json` side-car beside the index.

use std::path::PathBuf;
use std::process::ExitCode;

use sag2::{explore, open_recorded, QueryOptions};

use crate::options;

/// The usage line for this command.
pub const USAGE: &str = "sag2-cli explore --index <path> --document <id> [--limit <n>] \
[--source-dir <dir>] [--dict-dir <path>]\n\
Print the documents most related to one indexed document.  The relation is the \
cosine of title/heading-boosted TF-IDF term profiles (at most 64 terms, \
copyright/footer and import lines filtered), with at most five edges per \
document and at most sixteen evidence terms per edge.  The profile is cached in \
a <index>.explore.json side-car: the index schema and metadata are unchanged.  \
--source-dir is the source tree of a contentless (source_dir) index; a \
materialised index ignores it.  --limit defaults to 5 and is clamped to it.";

/// One validated `sag2-cli explore` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Request {
    index: PathBuf,
    document: i64,
    limit: usize,
    source_dir: Option<PathBuf>,
    dictionary_dir: Option<PathBuf>,
}

impl Request {
    /// Parse `explore`'s arguments.
    ///
    /// `Ok(None)` means `--help` asked for the usage text; `Err` is the
    /// message the caller prints before exiting 3.
    fn parse(args: &[String], usage: &str) -> Result<Option<Self>, String> {
        let mut index: Option<PathBuf> = None;
        let mut document: Option<i64> = None;
        let mut limit = explore::EDGE_LIMIT;
        let mut source_dir: Option<PathBuf> = None;
        let mut dictionary_dir: Option<PathBuf> = None;
        let mut at = 0;
        while at < args.len() {
            match args[at].as_str() {
                "-h" | "--help" => return Ok(None),
                "--index" => {
                    index = Some(PathBuf::from(options::value(
                        args, &mut at, "--index", usage,
                    )?))
                }
                "--document" => {
                    let text = options::value(args, &mut at, "--document", usage)?;
                    let parsed: i64 = text.parse().map_err(|_| {
                        format!("--document: {text:?} is not a document id (a positive integer)")
                    })?;
                    if parsed < 1 {
                        return Err("--document must be a positive integer".to_owned());
                    }
                    document = Some(parsed);
                }
                "--limit" => {
                    let text = options::value(args, &mut at, "--limit", usage)?;
                    limit = text
                        .parse()
                        .map_err(|_| format!("--limit: {text:?} is not a positive integer"))?;
                    if limit == 0 {
                        return Err("--limit must be at least 1".to_owned());
                    }
                }
                "--source-dir" => {
                    source_dir = Some(PathBuf::from(options::value(
                        args,
                        &mut at,
                        "--source-dir",
                        usage,
                    )?))
                }
                "--dict-dir" => {
                    dictionary_dir = Some(PathBuf::from(options::value(
                        args,
                        &mut at,
                        "--dict-dir",
                        usage,
                    )?))
                }
                flag => return Err(format!("unknown argument {flag}\n{usage}")),
            }
            at += 1;
        }
        let index = index.ok_or_else(|| format!("--index is required\n{usage}"))?;
        let document = document.ok_or_else(|| format!("--document is required\n{usage}"))?;
        Ok(Some(Request {
            index,
            document,
            limit,
            source_dir,
            dictionary_dir,
        }))
    }
}

/// Run `explore`.  Errors are returned as text; the caller prints them and
/// exits with code 3.
pub fn run(args: &[String]) -> Result<ExitCode, String> {
    let Some(request) = Request::parse(args, USAGE)? else {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    let dictionary_dir =
        options::recorded_dictionary_dir(&request.index, request.dictionary_dir.clone());
    let opened = open_recorded(
        &request.index,
        dictionary_dir.as_deref(),
        QueryOptions {
            source_dir: request.source_dir.clone(),
            ..QueryOptions::default()
        },
    )
    .map_err(|error| format!("cannot open {}: {error}", request.index.display()))?;

    let related = explore::related_documents(&opened, request.document, request.limit)
        .map_err(|error| format!("cannot explore document {}: {error}", request.document))?;

    println!("index:      {}", request.index.display());
    println!("profile:    {}", opened.profile());
    println!("document:   {}", request.document);
    println!("related:    {}", related.len());
    for (rank, document) in related.iter().enumerate() {
        println!(
            "{}\tdoc={}\tscore={:.6}\t{}\t{}\tevidence={}",
            rank + 1,
            document.document_id,
            document.score,
            document.title,
            document.path.as_deref().unwrap_or(""),
            document.evidence.join(" ")
        );
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::Request;

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn the_required_arguments_are_index_and_document() {
        let error = Request::parse(&arguments(&["--index", "i.sqlite"]), "usage")
            .expect_err("a document is required");
        assert!(error.contains("--document is required"), "got {error}");
        let error = Request::parse(&arguments(&["--document", "1"]), "usage")
            .expect_err("an index is required");
        assert!(error.contains("--index is required"), "got {error}");
    }

    #[test]
    fn the_document_is_a_positive_id_and_the_limit_a_positive_count() {
        assert!(
            Request::parse(&arguments(&["--index", "i", "--document", "0"]), "usage")
                .expect_err("zero is not a document id")
                .contains("positive integer")
        );
        assert!(Request::parse(
            &arguments(&["--index", "i", "--document", "1", "--limit", "0"]),
            "usage"
        )
        .expect_err("a zero limit is refused")
        .contains("at least 1"));
        let request = Request::parse(
            &arguments(&["--index", "i", "--document", "7", "--limit", "3"]),
            "usage",
        )
        .expect("valid arguments")
        .expect("not a help request");
        assert_eq!(request.document, 7);
        assert_eq!(request.limit, 3);
    }
}
