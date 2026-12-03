//! `sag2-cli grep`: literal text across the indexed files (`S7-5`).
//!
//! ```text
//! sag2-cli grep --index <path> --query <text> [--path <file-or-dir>]
//!                [--pattern <glob>] [--case-sensitive] [--context-lines <n>]
//!                [--offset <n>] [--length <n>] [--word] [--whole-line]
//!                [--source-dir <dir>] [--dict-dir <dir>] [--json]
//! ```

use std::path::PathBuf;
use std::process::ExitCode;

use crate::options;

/// The usage line for this command.
pub const USAGE: &str = "sag2-cli grep --index <path> --query <text> [--path <file-or-dir>] \
[--pattern <glob>] [--case-sensitive] [--context-lines <n>] [--offset <n>] \
[--length <n>] [--word] [--whole-line] [--source-dir <dir>] [--dict-dir <dir>] [--json]\n\n\
Matches the query literally (never as a regular expression) in the files the index's \
source_files map contains; a file on disk that was not indexed is never matched.  \
Matching is case-insensitive by default.  Files are visited in stored-path order and \
matches in source-position order; offsets and lengths are Unicode code points, the \
same coordinates `sag2-cli read` accepts, so a match can be read back with \
--offset/--length.  --path narrows to a file or directory prefix inside the index's \
source tree; --pattern is a glob over the path relative to it.  --word requires a \
non-word code point on both sides (grep -w) and --whole-line requires the match to \
be the line (grep -x).  --offset skips that many matches and --length caps the page \
(default 50).  The response is also bounded to 2000 code points of match plus \
context text; when either bound stops the page, has_more/truncated is set.  \
--context-lines defaults to 2.  Without --json each match prints a path:line:offset \
header followed by its context text.";

/// One validated `grep` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepCommand {
    /// `--index`: the index file to search through.
    pub index: PathBuf,
    /// `--query`: the literal text to find.
    pub query: String,
    /// `--path`: a file or directory prefix to search inside.
    pub path: Option<String>,
    /// `--pattern`: a glob over the path relative to `--path`.
    pub pattern: Option<String>,
    /// `--case-sensitive`: require the query's case (default off).
    pub case_sensitive: bool,
    /// `--context-lines`: context lines before and after each match.
    pub context_lines: usize,
    /// `--offset`: matches to skip.
    pub offset: usize,
    /// `--length`: the most matches to return.
    pub length: usize,
    /// `--word`: require non-word boundaries (`grep -w`).
    pub word: bool,
    /// `--whole-line`: require the match to be the line (`grep -x`).
    pub whole_line: bool,
    /// `--source-dir`: the source tree of a contentless index.
    pub source_dir: Option<PathBuf>,
    /// `--dict-dir`: an explicit dictionary directory.
    pub dictionary_dir: Option<PathBuf>,
    /// `--json`: emit the response object instead of text.
    pub json: bool,
}

impl GrepCommand {
    /// Parse `grep`'s arguments; `Ok(None)` means `--help`.
    pub fn parse(args: &[String], usage: &str) -> Result<Option<Self>, String> {
        let mut index: Option<PathBuf> = None;
        let mut query: Option<String> = None;
        let mut path: Option<String> = None;
        let mut pattern: Option<String> = None;
        let mut case_sensitive = false;
        let mut context_lines = sag2::GREP_DEFAULT_CONTEXT_LINES;
        let mut offset = 0_usize;
        let mut length = sag2::GREP_DEFAULT_LENGTH;
        let mut word = false;
        let mut whole_line = false;
        let mut source_dir: Option<PathBuf> = None;
        let mut dictionary_dir: Option<PathBuf> = None;
        let mut json = false;
        let mut at = 0;
        while at < args.len() {
            match args[at].as_str() {
                "-h" | "--help" => return Ok(None),
                "--index" => {
                    index = Some(PathBuf::from(options::value(
                        args, &mut at, "--index", usage,
                    )?))
                }
                "--query" => {
                    query = Some(options::value(args, &mut at, "--query", usage)?.to_owned())
                }
                "--path" => path = Some(options::value(args, &mut at, "--path", usage)?.to_owned()),
                "--pattern" => {
                    pattern = Some(options::value(args, &mut at, "--pattern", usage)?.to_owned())
                }
                "--case-sensitive" => case_sensitive = true,
                "--context-lines" => {
                    let text = options::value(args, &mut at, "--context-lines", usage)?;
                    context_lines = text.parse().map_err(|_| {
                        format!("--context-lines: {text:?} is not a non-negative integer")
                    })?;
                }
                "--offset" => {
                    let text = options::value(args, &mut at, "--offset", usage)?;
                    offset = text
                        .parse()
                        .map_err(|_| format!("--offset: {text:?} is not a non-negative integer"))?;
                }
                "--length" => {
                    let text = options::value(args, &mut at, "--length", usage)?;
                    length = text
                        .parse()
                        .map_err(|_| format!("--length: {text:?} is not a positive integer"))?;
                    if length == 0 {
                        return Err("--length must be at least 1".to_owned());
                    }
                }
                "--word" => word = true,
                "--whole-line" => whole_line = true,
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
                "--json" => json = true,
                other => return Err(format!("unknown option {other:?}\n{usage}")),
            }
            at += 1;
        }
        let index = index.ok_or_else(|| format!("--index is required\n{usage}"))?;
        let query = query.ok_or_else(|| format!("--query is required\n{usage}"))?;
        if query.is_empty() {
            return Err(format!("--query must not be empty\n{usage}"));
        }
        Ok(Some(GrepCommand {
            index,
            query,
            path,
            pattern,
            case_sensitive,
            context_lines,
            offset,
            length,
            word,
            whole_line,
            source_dir,
            dictionary_dir,
            json,
        }))
    }
}

/// Run `grep`.  Errors are returned as text; the caller prints them and exits
/// with code 3.
pub fn run(args: &[String]) -> Result<ExitCode, String> {
    let Some(request) = GrepCommand::parse(args, USAGE)? else {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    let dictionary_dir =
        options::recorded_dictionary_dir(&request.index, request.dictionary_dir.clone());
    let opened = sag2::open_recorded(
        &request.index,
        dictionary_dir.as_deref(),
        sag2::QueryOptions {
            source_dir: request.source_dir.clone(),
            ..sag2::QueryOptions::default()
        },
    )
    .map_err(|error| format!("cannot open {}: {error}", request.index.display()))?;
    let grep = sag2::GrepRequest {
        query: &request.query,
        path: request.path.as_deref(),
        pattern: request.pattern.as_deref(),
        case_sensitive: request.case_sensitive,
        context_lines: request.context_lines,
        offset: request.offset,
        length: request.length,
        word: request.word,
        whole_line: request.whole_line,
    };
    let response = sag2::grep(&opened, &grep).map_err(|error| error.to_string())?;
    if request.json {
        let matches: Vec<serde_json::Value> = response
            .matches
            .iter()
            .map(|hit| {
                serde_json::json!({
                    "path": hit.path,
                    "version": hit.version,
                    "line": hit.line,
                    "offset": hit.offset,
                    "length": hit.length,
                    "context_offset": hit.context_offset,
                    "content": hit.content,
                    "truncated": hit.truncated,
                })
            })
            .collect();
        let value = serde_json::json!({
            "query": response.query,
            "matches": matches,
            "offset": response.offset,
            "has_more": response.has_more,
            "next_offset": response.next_offset,
            "returned_characters": response.returned_characters,
            "character_limit": response.character_limit,
            "truncated": response.truncated,
        });
        println!(
            "{}",
            serde_json::to_string(&value).map_err(|error| error.to_string())?
        );
    } else {
        for hit in &response.matches {
            println!("{}:{}:{}", hit.path, hit.line, hit.offset);
            print!("{}", hit.content);
            if !hit.content.ends_with('\n') {
                println!();
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::GrepCommand;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn grep_flags_parse_with_the_documented_defaults() {
        let parsed = GrepCommand::parse(
            &args(&["--index", "i.sqlite", "--query", "needle"]),
            "usage",
        )
        .expect("valid")
        .expect("a request");
        assert!(!parsed.case_sensitive);
        assert_eq!(parsed.context_lines, sag2::GREP_DEFAULT_CONTEXT_LINES);
        assert_eq!(parsed.offset, 0);
        assert_eq!(parsed.length, sag2::GREP_DEFAULT_LENGTH);
        assert!(!parsed.word);
        assert!(!parsed.whole_line);
    }

    #[test]
    fn grep_refuses_an_empty_query_and_zero_length() {
        let error = GrepCommand::parse(&args(&["--index", "i.sqlite", "--query", ""]), "usage")
            .expect_err("an empty query is refused");
        assert!(error.contains("--query must not be empty"), "{error}");

        let error = GrepCommand::parse(
            &args(&["--index", "i.sqlite", "--query", "x", "--length", "0"]),
            "usage",
        )
        .expect_err("zero length is refused");
        assert!(error.contains("--length must be at least 1"), "{error}");
    }
}
