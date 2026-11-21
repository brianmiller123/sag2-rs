//! Inputs the bench cannot honour are usage errors, not panics or hangs
//! (audit 2026-11-21, F2/F6/F7).
//!
//! The bench documents exit `2` for a malformed command line and `3` for a
//! runtime failure.  A chunk target below two characters used to panic (exit
//! 101) in the library, a directory `--index` used to surface SQLite's opaque
//! `disk I/O error`, and a `--candidate-k` above `i64::MAX` wrapped SQLite's
//! signed `LIMIT` negative and spun the expansion interleave.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The `sag2-bench` binary under test.
const BENCH: &str = env!("CARGO_BIN_EXE_sag2-bench");

fn run(arguments: &[&str]) -> Output {
    Command::new(BENCH)
        .args(arguments)
        .output()
        .unwrap_or_else(|error| panic!("cannot run {BENCH} {arguments:?}: {error}"))
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr is UTF-8")
}

/// A fresh directory under `CARGO_TARGET_TMPDIR`, cleared before use.
fn scratch(name: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("bench-bounds-{name}"));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("clear the previous scratch directory");
    }
    fs::create_dir_all(&directory).expect("create the scratch directory");
    directory
}

fn queries(directory: &Path) -> PathBuf {
    let path = directory.join("queries.tsv");
    fs::write(&path, "q1\tthe anchor\n").expect("queries write");
    path
}

#[test]
fn a_directory_index_is_named_as_a_directory() {
    let directory = scratch("directory");
    let queries = queries(&directory);
    let as_index = directory.join("not-an-index");
    fs::create_dir(&as_index).expect("create the directory");
    let output = run(&[
        "query",
        "--index",
        as_index.to_str().expect("directory path"),
        "--queries",
        queries.to_str().expect("queries path"),
        "--repeat",
        "1",
    ]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("is a directory"),
        "the diagnostic must name the real cause: {}",
        stderr(&output)
    );
}

#[test]
fn values_the_library_cannot_honour_are_usage_errors() {
    let directory = scratch("values");
    let output_dir = directory.join("out");
    let output_path = output_dir.to_str().expect("output path");

    let refused = run(&[
        "build",
        "--synthetic",
        "docs=1,words=1",
        "--output",
        output_path,
        "--repeat",
        "1",
        "--chunk-chars",
        "1",
    ]);
    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("--chunk-chars must be at least 2"),
        "{}",
        stderr(&refused)
    );

    let queries = queries(&directory);
    let refused = run(&[
        "query",
        "--index",
        directory
            .join("missing.sqlite")
            .to_str()
            .expect("index path"),
        "--queries",
        queries.to_str().expect("queries path"),
        "--candidate-k",
        "9223372036854775808",
    ]);
    assert_eq!(refused.status.code(), Some(2), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("--candidate-k must be at most 9223372036854775807"),
        "{}",
        stderr(&refused)
    );
}

/// `search-dump` is a dev tool, but its flags are still a usage contract: a
/// value the library would silently reinterpret must be exit 2 before any
/// index is opened.  The parse runs first, so a missing index path suffices.
#[test]
fn search_dump_flag_values_are_usage_errors() {
    let directory = scratch("search-dump");
    let queries = queries(&directory);
    let index = directory.join("missing.sqlite");
    let queries = queries.to_str().expect("queries path");
    let index = index.to_str().expect("index path");

    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["--max-hops", "3"], "--max-hops must be 0, 1 or 2"),
        (
            vec!["--candidate-k", "0"],
            "--candidate-k must be at least 1",
        ),
        (
            vec!["--candidate-k", "9223372036854775808"],
            "--candidate-k must be at most 9223372036854775807",
        ),
        (
            vec!["--expansion-term-limit", "0"],
            "--expansion-term-limit must be at least 1",
        ),
        (
            vec!["--judge", "oracle"],
            "--judge \"oracle\" is not available",
        ),
        (
            vec!["--max-hops", "1", "--max-hops", "1"],
            "--max-hops may be given only once",
        ),
    ];
    for (extra, expected) in cases {
        let mut arguments = vec![
            "search-dump",
            "--index",
            index,
            "--queries",
            queries,
            "--judge",
            "parity",
        ];
        arguments.extend(extra.iter().copied());
        let output = run(&arguments);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{arguments:?}: {}",
            stderr(&output)
        );
        assert!(
            stderr(&output).contains(expected),
            "{arguments:?}: expected {expected:?} in {}",
            stderr(&output)
        );
    }
}
