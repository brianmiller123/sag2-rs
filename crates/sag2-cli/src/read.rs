//! `sag2-cli read`: one page of an indexed source file (`S7-5`).
//!
//! ```text
//! sag2-cli read --index <path> --path <file> [--offset <n>] [--length <n>]
//!                [--source-dir <dir>] [--dict-dir <dir>] [--json]
//! ```

use std::path::PathBuf;
use std::process::ExitCode;

use crate::options;

/// The usage line for this command.
pub const USAGE: &str = "sag2-cli read --index <path> --path <file> [--offset <n>] \
[--length <n>] [--source-dir <dir>] [--dict-dir <dir>] [--json]\n\n\
--path names a file present in the index's source_files map; a value that is not \
indexed is refused, and a directory prefix that selects several documents is \
ambiguous.  --offset is a Unicode code-point offset (default 0) and --length the \
most code points to return (default 2000, capped at 10000); an offset past the end \
is clamped to an empty final page, and the JSON form reports total_characters, \
has_more and next_offset for the next page.  The body is the sha256-verified source \
read the query materialiser uses, so a file edited or deleted since the build fails \
instead of returning stale text.  --source-dir is the source tree of a contentless \
index.  Without --json the page is printed byte for byte.";

/// One validated `read` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadCommand {
    /// `--index`: the index file to read through.
    pub index: PathBuf,
    /// `--path`: the stored file to read.
    pub path: String,
    /// `--offset`: the first code point (default 0).
    pub offset: usize,
    /// `--length`: the most code points to return (default 2000).
    pub length: usize,
    /// `--source-dir`: the source tree of a contentless index.
    pub source_dir: Option<PathBuf>,
    /// `--dict-dir`: an explicit dictionary directory.
    pub dictionary_dir: Option<PathBuf>,
    /// `--json`: emit the paged result object instead of the raw page.
    pub json: bool,
}

impl ReadCommand {
    /// Parse `read`'s arguments; `Ok(None)` means `--help`.
    pub fn parse(args: &[String], usage: &str) -> Result<Option<Self>, String> {
        let mut index: Option<PathBuf> = None;
        let mut path: Option<String> = None;
        let mut offset = 0_usize;
        let mut length = sag2::READ_DEFAULT_LENGTH;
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
                "--path" => path = Some(options::value(args, &mut at, "--path", usage)?.to_owned()),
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
        let path = path.ok_or_else(|| format!("--path is required\n{usage}"))?;
        if path.is_empty() {
            return Err(format!("--path must not be empty\n{usage}"));
        }
        Ok(Some(ReadCommand {
            index,
            path,
            offset,
            length,
            source_dir,
            dictionary_dir,
            json,
        }))
    }
}

/// Run `read`.  Errors are returned as text; the caller prints them and exits
/// with code 3.
pub fn run(args: &[String]) -> Result<ExitCode, String> {
    let Some(request) = ReadCommand::parse(args, USAGE)? else {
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
    let result = sag2::read(&opened, &request.path, request.offset, request.length)
        .map_err(|error| error.to_string())?;
    if request.json {
        let value = serde_json::json!({
            "version": result.version,
            "total_characters": result.total_characters,
            "has_more": result.has_more,
            "next_offset": result.next_offset,
            "content": result.content,
        });
        println!(
            "{}",
            serde_json::to_string(&value).map_err(|error| error.to_string())?
        );
    } else {
        print!("{}", result.content);
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::ReadCommand;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn read_flags_parse_with_the_documented_defaults() {
        let parsed = ReadCommand::parse(&args(&["--index", "i.sqlite", "--path", "a.md"]), "usage")
            .expect("valid")
            .expect("a request");
        assert_eq!(parsed.offset, 0);
        assert_eq!(parsed.length, sag2::READ_DEFAULT_LENGTH);
        assert!(!parsed.json);
    }

    #[test]
    fn read_refuses_zero_length_and_missing_arguments() {
        let error = ReadCommand::parse(
            &args(&["--index", "i.sqlite", "--path", "a.md", "--length", "0"]),
            "usage",
        )
        .expect_err("zero length is refused");
        assert!(error.contains("--length must be at least 1"), "{error}");

        let error = ReadCommand::parse(&args(&["--index", "i.sqlite"]), "usage")
            .expect_err("path is required");
        assert!(error.contains("--path is required"), "{error}");
    }
}
