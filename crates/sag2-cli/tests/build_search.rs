//! End-to-end `build` + `search` on the real binary.
//!
//! The unit tests cover the argument parsing; this drives the process the way
//! the README shows it, including the exit codes of the failure paths.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sag2-cli"))
        .args(arguments)
        // A developer's exported dictionary belongs to their own indexes; every
        // profile except Japanese refuses one, so an inherited value would turn
        // these tests into environment probes.
        .env_remove("SAG2_DICT_DIR")
        .output()
        .expect("the binary runs")
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("stdout is UTF-8")
}

/// [`run`] with `SAG2_DICT_DIR` set, for the ambient-state cases.
fn run_with_dictionary_environment(arguments: &[&str], dictionary: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sag2-cli"))
        .args(arguments)
        .env("SAG2_DICT_DIR", dictionary)
        .output()
        .expect("the binary runs")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("stderr is UTF-8")
}

fn write_corpus(directory: &Path) -> String {
    let path = directory.join("corpus.jsonl");
    fs::write(
        &path,
        concat!(
            "{\"title\":\"Straße\",\"text\":\"Die Straße führt zum alten Hafen. Der Hafen ist ruhig.\"}\n",
            "{\"title\":\"Markt\",\"text\":\"Der Markt öffnet am Morgen. Die Straße zum Markt ist voll.\"}\n",
        ),
    )
    .expect("corpus writes");
    path.to_string_lossy().into_owned()
}

#[test]
fn build_then_search_round_trips() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = write_corpus(directory.path());
    let index = directory.path().join("de.sqlite");

    let built = run(&[
        "build",
        "--input",
        &corpus,
        "--output",
        index.to_str().expect("index path"),
        "--profile",
        "multilingual-v1-de",
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    let built_stdout = stdout(&built);
    for expected in [
        "profile:     multilingual-v1-de",
        "documents:   2",
        "action:      Built",
    ] {
        assert!(
            built_stdout.contains(expected),
            "missing {expected:?} in:\n{built_stdout}"
        );
    }

    let found = run(&[
        "search",
        "--index",
        index.to_str().expect("index path"),
        "--query",
        "STRASSE",
    ]);
    assert_eq!(found.status.code(), Some(0), "{}", stderr(&found));
    let found_stdout = stdout(&found);
    for expected in [
        "profile:    multilingual-v1-de",
        "mode:       lexical",
        "expression: \"strasse\"",
        "hits:       2",
        "doc=1",
    ] {
        assert!(
            found_stdout.contains(expected),
            "missing {expected:?} in:\n{found_stdout}"
        );
    }

    let phrase3 = run(&[
        "search",
        "--index",
        index.to_str().expect("index path"),
        "--query",
        "STRASSE",
        "--query-mode",
        "phrase3",
        "--limit",
        "1",
        "--judge",
        "oracle",
    ]);
    assert_eq!(phrase3.status.code(), Some(0), "{}", stderr(&phrase3));
    let phrase3_stdout = stdout(&phrase3);
    assert!(phrase3_stdout.contains("mode:       phrase3"));
    assert!(phrase3_stdout.contains("judge:      oracle"));
}

#[test]
fn refused_open_exits_three_with_the_typed_error() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = write_corpus(directory.path());
    let index = directory.path().join("de.sqlite");
    assert_eq!(
        run(&[
            "build",
            "--input",
            &corpus,
            "--output",
            index.to_str().expect("index path"),
            "--profile",
            "multilingual-v1-de",
        ])
        .status
        .code(),
        Some(0)
    );

    // T1's language-less identifier is never mapped onto a language.
    let connection = rusqlite::Connection::open(&index).expect("open the index");
    connection
        .execute(
            "UPDATE rust_index_metadata SET value='multilingual-v1' WHERE key='analysis'",
            [],
        )
        .expect("tamper the recorded profile");
    drop(connection);
    let legacy = run(&[
        "search",
        "--index",
        index.to_str().expect("index path"),
        "--query",
        "strasse",
    ]);
    assert_eq!(legacy.status.code(), Some(3));
    assert!(
        stderr(&legacy).contains("is not one this build knows"),
        "{}",
        stderr(&legacy)
    );

    let missing = run(&[
        "search",
        "--index",
        directory.path().join("nope.sqlite").to_str().expect("path"),
        "--query",
        "x",
    ]);
    assert_eq!(missing.status.code(), Some(3));
    assert!(
        stderr(&missing).contains("index not found"),
        "{}",
        stderr(&missing)
    );

    let dictionary = run(&[
        "build",
        "--input",
        &corpus,
        "--output",
        directory.path().join("ja.sqlite").to_str().expect("path"),
        "--profile",
        "multilingual-v1-ja",
    ]);
    assert_eq!(dictionary.status.code(), Some(3));
    assert!(
        stderr(&dictionary).contains("needs a dictionary directory"),
        "{}",
        stderr(&dictionary)
    );

    let profile = run(&[
        "build",
        "--input",
        &corpus,
        "--output",
        directory.path().join("x.sqlite").to_str().expect("path"),
        "--profile",
        "multilingual-v1",
    ]);
    assert_eq!(profile.status.code(), Some(3));
    assert!(
        stderr(&profile).contains("unknown analysis profile"),
        "{}",
        stderr(&profile)
    );
}

/// A dictionary directory is refused by every profile that does not read one.
///
/// Silently ignoring an explicit `--dict-dir` is how a Korean build comes to
/// look as though it ran morphological analysis, so the index boundary and the
/// CLI both report it.
#[test]
fn an_explicit_dictionary_directory_is_refused_by_a_dictionary_free_profile() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = write_corpus(directory.path());
    let dictionary = tempfile::tempdir().expect("dictionary dir");

    for profile in ["multilingual-v1-ko", "sag2-zh-v1"] {
        let index = directory.path().join(format!("{profile}.sqlite"));
        let refused = run(&[
            "build",
            "--input",
            &corpus,
            "--output",
            index.to_str().expect("index path"),
            "--profile",
            profile,
            "--dict-dir",
            dictionary.path().to_str().expect("dictionary path"),
        ]);
        assert_eq!(refused.status.code(), Some(3), "{}", stderr(&refused));
        assert!(
            stderr(&refused).contains(&format!("profile {profile} does not use a dictionary")),
            "{}",
            stderr(&refused)
        );
        assert!(!index.exists(), "a refused build must not write an index");

        // The same profile builds without one: neither reads a dictionary.
        let built = run(&[
            "build",
            "--input",
            &corpus,
            "--output",
            index.to_str().expect("index path"),
            "--profile",
            profile,
        ]);
        assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
        assert!(
            stdout(&built).contains(&format!("profile:     {profile}")),
            "{}",
            stdout(&built)
        );
    }
}

/// `SAG2_DICT_DIR` is ambient state: it outlives the build that exported it and
/// must not turn an unrelated dictionary-free build into a failure.
#[test]
fn an_ambient_dictionary_directory_is_ignored_by_a_dictionary_free_profile() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = write_corpus(directory.path());
    let dictionary = tempfile::tempdir().expect("dictionary dir");

    for profile in ["multilingual-v1-ko", "sag2-zh-v1"] {
        let index = directory.path().join(format!("ambient-{profile}.sqlite"));
        let built = run_with_dictionary_environment(
            &[
                "build",
                "--input",
                &corpus,
                "--output",
                index.to_str().expect("index path"),
                "--profile",
                profile,
            ],
            dictionary.path(),
        );
        assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
        assert!(
            index.exists(),
            "the ambient variable must not stop the build"
        );
        assert!(
            stdout(&built).contains(&format!("profile:     {profile}")),
            "{}",
            stdout(&built)
        );
    }
}

/// `golden/<relative>`, resolved for the one fixture this test reads.
///
/// The goldens are part of the repository, not of the crate: a checkout that
/// lost `golden/` must fail here rather than quietly pass.  Only a crate
/// unpacked from its `.crate` may skip, and the opt-in is exactly
/// `SAG2_SKIP_GOLDEN=1` — `=0`, `=true` or an empty value still fail; the
/// printed reason is libtest-captured and needs `--nocapture` to show.
fn fixture(relative: &str) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../golden")
        .join(relative);
    if path.is_file() {
        return Some(path);
    }
    let reason = format!(
        "{} is missing: it belongs to the repository checkout, not to this crate",
        path.display()
    );
    if std::env::var("SAG2_SKIP_GOLDEN").as_deref() == Ok("1") {
        eprintln!("skipping: {reason} (SAG2_SKIP_GOLDEN=1)");
        return None;
    }
    panic!("{reason}; testing an unpacked crate requires SAG2_SKIP_GOLDEN=1");
}

/// The committed `golden/indexes/C0.sqlite` was written by `sag2.py`, which
/// predates `rust_index_metadata.analysis`; `search` must read it back through
/// the reference pipeline rather than refuse or guess.
#[test]
fn a_python_built_index_reads_back_through_the_recorded_profile() {
    let Some(fixture) = fixture("indexes/C0.sqlite") else {
        return;
    };
    let found = run(&[
        "search",
        "--index",
        fixture.to_str().expect("fixture path"),
        "--query",
        "anchor birthplace",
        "--limit",
        "3",
    ]);
    assert_eq!(found.status.code(), Some(0), "{}", stderr(&found));
    let found_stdout = stdout(&found);
    for expected in [
        "profile:    sag2-zh-v1",
        "expression: \"anchor\" OR \"birthplace\"",
        "hits:       3",
        "doc=1",
        "Anchor",
    ] {
        assert!(
            found_stdout.contains(expected),
            "missing {expected:?} in:\n{found_stdout}"
        );
    }
}
