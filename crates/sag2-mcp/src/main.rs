//! `sag2-mcp` — serve one SAG2 index over MCP's stdio transport.
//!
//! ```text
//! sag2-mcp --index <path> [--source-dir <dir>] [--dict-dir <dir>]
//! ```
//!
//! JSON-RPC messages arrive one per line on stdin and responses leave on
//! stdout; diagnostics go to stderr through `SAG2_LOG`.  The process is
//! read-only: the four tools only read the index and the source tree.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sag2::QueryOptions;

/// The usage text printed for `--help` and for an argument error.
const USAGE: &str = "sag2-mcp --index <path> [--source-dir <dir>] [--dict-dir <dir>]\n\n\
Serves the read-only MCP tools sag2_search, sag2_read, sag2_grep and sag2_list over \
newline-delimited JSON-RPC 2.0 on stdin/stdout.  --source-dir is the source tree of \
a contentless (default) index; a materialised index ignores it.  --dict-dir resolves \
a Japanese index's runtime dictionary; SAG2_DICT_DIR is read only for a profile \
that needs one.  Diagnostics go to stderr via SAG2_LOG.";

fn main() -> ExitCode {
    sag2::init_logging();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("sag2-mcp: {message}");
            ExitCode::from(3)
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index: Option<PathBuf> = None;
    let mut source_dir: Option<PathBuf> = None;
    let mut dictionary_dir: Option<PathBuf> = None;
    let mut at = 0;
    while at < args.len() {
        match args[at].as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--index" => {
                at += 1;
                index = Some(PathBuf::from(next_value(&args, at, "--index")?));
            }
            "--source-dir" => {
                at += 1;
                source_dir = Some(PathBuf::from(next_value(&args, at, "--source-dir")?));
            }
            "--dict-dir" => {
                at += 1;
                dictionary_dir = Some(PathBuf::from(next_value(&args, at, "--dict-dir")?));
            }
            other => return Err(format!("unknown option {other:?}\n{USAGE}")),
        }
        at += 1;
    }
    let index = index.ok_or_else(|| format!("--index is required\n{USAGE}"))?;
    let dictionary_dir = recorded_dictionary_dir(&index, dictionary_dir);
    let opened = sag2::open_recorded(
        &index,
        dictionary_dir.as_deref(),
        QueryOptions {
            source_dir,
            ..QueryOptions::default()
        },
    )
    .map_err(|failure| format!("cannot open {}: {failure}", index.display()))?;

    let server = sag2_mcp::Server::new(opened);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    server
        .run_stdio(stdin.lock(), stdout.lock())
        .map_err(|failure| format!("stdio: {failure}"))
}

fn next_value<'a>(args: &'a [String], at: usize, flag: &str) -> Result<&'a str, String> {
    args.get(at)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
}

/// The dictionary directory for the index's recorded profile.
///
/// An explicit `--dict-dir` is passed through untouched.  `SAG2_DICT_DIR` is
/// ambient state, so it is read only when the recorded profile segments with a
/// dictionary; an unreadable index is left for `open_recorded` to report.
fn recorded_dictionary_dir(path: &Path, explicit: Option<PathBuf>) -> Option<PathBuf> {
    if explicit.is_some() {
        return explicit;
    }
    let recorded = sag2::inspect(path)
        .ok()
        .and_then(|existing| sag2::recorded_profile(&existing).ok())?;
    recorded.dictionary_language()?;
    std::env::var_os("SAG2_DICT_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}
