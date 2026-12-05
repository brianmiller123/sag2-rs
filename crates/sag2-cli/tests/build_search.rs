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
fn null_path_chunks_like_document_md() {
    // `sag2.py:182` defaults the insert chunking only for a *missing* key;
    // a present null is falsy in `chunking.py:67`, so the row is chunked as
    // `document.md` and the Markdown heading is parsed.
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = directory.path().join("corpus.jsonl");
    fs::write(
        &corpus,
        "{\"title\":\"doc\",\"text\":\"# heading\\n\\nbody\",\"path\":null}\n",
    )
    .expect("corpus writes");
    let index = directory.path().join("index.sqlite");
    let built = run(&[
        "build",
        "--input",
        corpus.to_str().expect("corpus path"),
        "--output",
        index.to_str().expect("index path"),
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    let db = rusqlite::Connection::open(&index).expect("open index");
    let rows: Vec<(String, String)> = db
        .prepare("SELECT heading, content FROM chunks ORDER BY id")
        .expect("statement")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("values");
    assert_eq!(rows, [("heading".to_owned(), "body".to_owned())]);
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
fn an_empty_query_reports_no_hits_on_both_paths() {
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
    let index = index.to_str().expect("index path").to_owned();

    // A query whose tokenisation is empty — no characters, only punctuation —
    // is the empty FTS expression.  FTS5 rejects that expression
    // (`fts5: syntax error near ""`), so the retrieval path must not hand it to
    // SQLite: the reference breaks out of `search_sag2` before retrieving
    // (`sag2.py:956`), and a legal query with no candidates is not a usage error.
    for query in ["", "?!"] {
        let plain = run(&["search", "--index", &index, "--query", query]);
        assert_eq!(
            plain.status.code(),
            Some(0),
            "query {query:?}: {}",
            stderr(&plain)
        );
        let plain_stdout = stdout(&plain);
        assert!(
            plain_stdout.contains("expression: \n") && plain_stdout.contains("hits:       0"),
            "query {query:?}:\n{plain_stdout}"
        );

        let judged = run(&[
            "search", "--index", &index, "--query", query, "--judge", "oracle",
        ]);
        assert_eq!(
            judged.status.code(),
            Some(0),
            "query {query:?}: {}",
            stderr(&judged)
        );
        let judged_stdout = stdout(&judged);
        assert!(
            judged_stdout.contains("candidates: 0"),
            "query {query:?}:\n{judged_stdout}"
        );
    }
}

#[test]
fn the_query_character_cap_bounds_the_search_command() {
    // 2001 characters are refused before any index work: the path below does
    // not exist, so reaching the open would print a different failure.
    let too_long = "a".repeat(2001);
    let refused = run(&[
        "search",
        "--index",
        "does-not-exist.sqlite",
        "--query",
        &too_long,
    ]);
    assert_eq!(refused.status.code(), Some(3), "{}", stderr(&refused));
    let error = stderr(&refused);
    assert!(
        error.contains("the query is 2001 characters; the limit is 2000"),
        "{error}"
    );
    assert!(
        !error.contains("cannot open"),
        "the cap runs before the index open: {error}"
    );

    // Exactly 2000 characters is accepted and searched normally.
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

    let at_cap = "a".repeat(2000);
    let accepted = run(&[
        "search",
        "--index",
        index.to_str().expect("index path"),
        "--query",
        &at_cap,
    ]);
    assert_eq!(accepted.status.code(), Some(0), "{}", stderr(&accepted));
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

#[test]
fn build_refuses_a_foreign_database_unless_forced() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = write_corpus(directory.path());
    let notes = directory.path().join("notes.db");
    {
        let db = rusqlite::Connection::open(&notes).expect("create the database");
        db.execute_batch(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             INSERT INTO notes VALUES (1, 'keep me');
             CREATE TABLE metadata (signature TEXT NOT NULL);
             INSERT INTO metadata VALUES ('notes signature');",
        )
        .expect("the foreign schema");
    }
    let before = fs::read(&notes).expect("the database bytes");
    let output = notes.to_str().expect("path");

    let refused = run(&["build", "--input", &corpus, "--output", output]);
    assert_eq!(refused.status.code(), Some(3), "{}", stderr(&refused));
    let message = stderr(&refused);
    assert!(
        message.contains("does not own") && message.contains("--force"),
        "the refusal must name the cause and the override: {message}"
    );
    assert_eq!(
        fs::read(&notes).expect("the database bytes after the refusal"),
        before,
        "a refused build must not touch the database"
    );

    let forced = run(&["build", "--input", &corpus, "--output", output, "--force"]);
    assert_eq!(forced.status.code(), Some(0), "{}", stderr(&forced));
    assert!(
        stdout(&forced).contains("action:      Rebuilt"),
        "the forced build must report its action:\n{}",
        stdout(&forced)
    );

    let db = rusqlite::Connection::open(&notes).expect("reopen the forced index");
    let body: String = db
        .query_row("SELECT body FROM notes", [], |row| row.get(0))
        .expect("the user's row survives");
    assert_eq!(body, "keep me");
}

/// The reference reads `str(doc.get("idx", position)).rsplit("_", 1)[0]`
/// (`sag2.py:187`), so the three corpus shapes render `"0"`, `"None"` and
/// `"src"` respectively.  A loader that treats an explicit null like a missing
/// key silently writes the position instead (`"1"` here).
#[test]
fn a_null_idx_writes_the_reference_source_id() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = directory.path().join("idx.jsonl");
    fs::write(
        &corpus,
        concat!(
            "{\"title\":\"absent\",\"text\":\"alpha text.\"}\n",
            "{\"title\":\"null\",\"text\":\"beta text.\",\"idx\":null}\n",
            "{\"title\":\"present\",\"text\":\"gamma text.\",\"idx\":\"src_7\"}\n",
        ),
    )
    .expect("corpus writes");
    let index = directory.path().join("idx.sqlite");
    let built = run(&[
        "build",
        "--input",
        corpus.to_str().expect("corpus path"),
        "--output",
        index.to_str().expect("index path"),
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));

    let db = rusqlite::Connection::open(&index).expect("reopen the index");
    let rows: Vec<(i64, String, String)> = db
        .prepare("SELECT document_id, title, source_id FROM chunks ORDER BY id")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(
        rows,
        vec![
            (1, "absent".to_owned(), "0".to_owned()),
            (2, "null".to_owned(), "None".to_owned()),
            (3, "present".to_owned(), "src".to_owned()),
        ],
        "absent falls back to the position; a present null is str(None)"
    );
}

#[test]
fn a_chunk_target_below_two_is_rejected_before_the_output_exists() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = write_corpus(directory.path());
    let index = directory.path().join("out.sqlite");
    let refused = run(&[
        "build",
        "--input",
        &corpus,
        "--output",
        index.to_str().expect("index path"),
        "--chunk-chars",
        "1",
    ]);
    assert_eq!(refused.status.code(), Some(3), "{}", stderr(&refused));
    let message = stderr(&refused);
    assert!(
        message.contains("--chunk-chars must be at least 2"),
        "the refusal must name the floor: {message}"
    );
    assert!(
        !index.exists(),
        "a rejected argument must not create the output file"
    );
}

#[test]
fn a_directory_path_is_named_as_a_directory() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = write_corpus(directory.path());
    let as_directory = directory.path().join("not-an-index");
    fs::create_dir(&as_directory).expect("create the directory");
    let path = as_directory.to_str().expect("directory path");

    let refused = run(&["build", "--input", &corpus, "--output", path]);
    assert_eq!(refused.status.code(), Some(3), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("is a directory"),
        "the diagnostic must name the real cause: {}",
        stderr(&refused)
    );

    let refused = run(&["search", "--index", path, "--query", "harbour"]);
    assert_eq!(refused.status.code(), Some(3), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("is a directory"),
        "the diagnostic must name the real cause: {}",
        stderr(&refused)
    );
}

#[test]
fn a_limit_beyond_sqlites_signed_range_is_rejected() {
    let directory = tempfile::tempdir().expect("temp dir");
    let missing = directory.path().join("missing.sqlite");
    let path = missing.to_str().expect("index path");
    let refused = run(&[
        "search",
        "--index",
        path,
        "--query",
        "harbour",
        "--limit",
        "9223372036854775808",
    ]);
    assert_eq!(refused.status.code(), Some(3), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("--limit must be at most 9223372036854775807"),
        "the refusal must name the SQLite ceiling: {}",
        stderr(&refused)
    );

    // `i64::MAX` itself parses; the failure is then the missing index, not the
    // limit, so the value is not rejected one below the ceiling.
    let accepted = run(&[
        "search",
        "--index",
        path,
        "--query",
        "harbour",
        "--limit",
        "9223372036854775807",
    ]);
    assert_eq!(accepted.status.code(), Some(3), "{}", stderr(&accepted));
    assert!(
        stderr(&accepted).contains("cannot open"),
        "{}",
        stderr(&accepted)
    );
}

#[test]
fn build_with_swap_round_trips_and_replaces_the_previous_index() {
    // `--swap` builds beside the destination and renames over it.  The CLI
    // contract is the in-place one plus the printed action: a first build is
    // `Built`, a changed corpus is `Rebuilt`, and `search` reads whichever
    // artifact the rename installed.
    let directory = tempfile::tempdir().expect("temp dir");
    let index = directory.path().join("de.sqlite");
    let path = index.to_str().expect("index path");

    let first = directory.path().join("first.jsonl");
    fs::write(
        &first,
        "{\"title\":\"Erste\",\"text\":\"alpha beta gamma\"}\n",
    )
    .expect("first corpus writes");
    let built = run(&[
        "build",
        "--input",
        first.to_str().expect("corpus path"),
        "--output",
        path,
        "--swap",
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    assert!(
        stdout(&built).contains("action:      Built"),
        "{}",
        stdout(&built)
    );

    let found = run(&["search", "--index", path, "--query", "alpha"]);
    assert_eq!(found.status.code(), Some(0), "{}", stderr(&found));
    assert!(
        stdout(&found).contains("hits:       1"),
        "{}",
        stdout(&found)
    );

    let second = directory.path().join("second.jsonl");
    fs::write(
        &second,
        "{\"title\":\"Zweite\",\"text\":\"epsilon zeta eta\"}\n",
    )
    .expect("second corpus writes");
    let rebuilt = run(&[
        "build",
        "--input",
        second.to_str().expect("corpus path"),
        "--output",
        path,
        "--swap",
    ]);
    assert_eq!(rebuilt.status.code(), Some(0), "{}", stderr(&rebuilt));
    assert!(
        stdout(&rebuilt).contains("action:      Rebuilt"),
        "{}",
        stdout(&rebuilt)
    );

    let stale = run(&["search", "--index", path, "--query", "alpha"]);
    assert_eq!(stale.status.code(), Some(0), "{}", stderr(&stale));
    assert!(
        stdout(&stale).contains("hits:       0"),
        "the swapped-in index must not serve the old corpus:\n{}",
        stdout(&stale)
    );
    let fresh = run(&["search", "--index", path, "--query", "epsilon"]);
    assert_eq!(fresh.status.code(), Some(0), "{}", stderr(&fresh));
    assert!(
        stdout(&fresh).contains("hits:       1"),
        "{}",
        stdout(&fresh)
    );
}

/// `--walk-policy` is the opt-in directory selector: without it a directory
/// input keeps every entry (as before); with it hidden directories, ignore
/// rules and the extension allow-list decide the corpus.  A JSONL input is
/// refused because it has no tree to walk.
#[test]
fn walk_policy_filters_a_directory_input_and_refuses_a_jsonl_one() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("documents");
    fs::create_dir_all(tree.join(".hidden")).expect("hidden directory");
    fs::write(tree.join("keep.md"), "The harbour is quiet.\n").expect("keep");
    fs::write(tree.join("notes.txt"), "Notes are dropped.\n").expect("notes");
    fs::write(tree.join(".hidden/inside.md"), "Hidden text.\n").expect("hidden file");
    fs::write(tree.join(".gitignore"), "notes.txt\n").expect("gitignore");
    let input = tree.to_str().expect("tree path");

    let default = run(&[
        "build",
        "--input",
        input,
        "--output",
        directory
            .path()
            .join("default.sqlite")
            .to_str()
            .expect("index path"),
    ]);
    assert_eq!(default.status.code(), Some(0), "{}", stderr(&default));
    assert!(
        stdout(&default).contains("documents:   4"),
        "the default walker keeps every entry:\n{}",
        stdout(&default)
    );

    let policed = run(&[
        "build",
        "--input",
        input,
        "--output",
        directory
            .path()
            .join("policed.sqlite")
            .to_str()
            .expect("index path"),
        "--walk-policy",
    ]);
    assert_eq!(policed.status.code(), Some(0), "{}", stderr(&policed));
    assert!(
        stdout(&policed).contains("documents:   1"),
        "the policy keeps only keep.md:\n{}",
        stdout(&policed)
    );

    let corpus = write_corpus(directory.path());
    let refused = run(&[
        "build",
        "--input",
        &corpus,
        "--output",
        directory
            .path()
            .join("refused.sqlite")
            .to_str()
            .expect("index path"),
        "--walk-policy",
    ]);
    assert_eq!(refused.status.code(), Some(3));
    assert!(
        stderr(&refused).contains("--walk-policy needs a directory --input"),
        "{}",
        stderr(&refused)
    );
}

/// `--skip-invalid` is the opt-in per-file isolation for a directory input:
/// the undecodable file is reported on stderr with a count, the readable files
/// are indexed, a repaired file is picked up by the next build (the skipped
/// path stays in the fingerprint), and the default build still fails before
/// the corpus exists.  The flag is refused for a JSONL input.
#[test]
fn skip_invalid_indexes_the_readable_files_and_reports_the_rest() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("documents");
    fs::create_dir_all(&tree).expect("documents directory");
    fs::write(tree.join("a-harbour.md"), "The harbour is quiet.\n").expect("a file");
    fs::write(tree.join("m-bad.md"), [0xff, 0xfe]).expect("the undecodable file");
    fs::write(tree.join("z-market.md"), "The market is loud.\n").expect("z file");
    let input = tree.to_str().expect("tree path");

    let default_index = directory.path().join("default.sqlite");
    let default = run(&[
        "build",
        "--input",
        input,
        "--output",
        default_index.to_str().expect("index path"),
    ]);
    assert_eq!(default.status.code(), Some(3), "{}", stderr(&default));
    assert!(
        stderr(&default).contains("m-bad.md is not valid UTF-8"),
        "{}",
        stderr(&default)
    );
    assert!(
        !default_index.exists(),
        "the default load fails before the index is created"
    );

    let index = directory.path().join("tolerant.sqlite");
    let tolerant = run(&[
        "build",
        "--input",
        input,
        "--output",
        index.to_str().expect("index path"),
        "--skip-invalid",
    ]);
    assert_eq!(tolerant.status.code(), Some(0), "{}", stderr(&tolerant));
    assert!(
        stdout(&tolerant).contains("documents:   2"),
        "{}",
        stdout(&tolerant)
    );
    let warnings = stderr(&tolerant);
    for expected in [
        "warning: skipped m-bad.md: not valid UTF-8",
        "warning: 1 input file(s) skipped",
    ] {
        assert!(
            warnings.contains(expected),
            "missing {expected:?} in:\n{warnings}"
        );
    }
    let db = rusqlite::Connection::open(&index).expect("open the index");
    let documents: i64 = db
        .query_row(
            "SELECT COUNT(DISTINCT document_id) FROM chunks",
            [],
            |row| row.get(0),
        )
        .expect("document count");
    assert_eq!(documents, 2);

    // The skipped path is part of the fingerprint, so repairing it changes the
    // signature and the next build indexes it.
    fs::write(tree.join("m-bad.md"), "The bridge is old.\n").expect("repair the file");
    let repaired = run(&[
        "build",
        "--input",
        input,
        "--output",
        index.to_str().expect("index path"),
        "--skip-invalid",
    ]);
    assert_eq!(repaired.status.code(), Some(0), "{}", stderr(&repaired));
    assert!(
        stdout(&repaired).contains("documents:   3"),
        "{}",
        stdout(&repaired)
    );
    assert!(
        !stderr(&repaired).contains("skipped"),
        "{}",
        stderr(&repaired)
    );
    assert!(
        stdout(&repaired).contains("action:      Rebuilt"),
        "{}",
        stdout(&repaired)
    );

    let corpus = write_corpus(directory.path());
    let refused = run(&[
        "build",
        "--input",
        &corpus,
        "--output",
        directory
            .path()
            .join("refused.sqlite")
            .to_str()
            .expect("index path"),
        "--skip-invalid",
    ]);
    assert_eq!(refused.status.code(), Some(3));
    assert!(
        stderr(&refused).contains("--skip-invalid needs a directory --input"),
        "{}",
        stderr(&refused)
    );
}

/// `--with-line-columns` is the opt-in citation surface: the fifth tab field
/// is the derived 1-based line and code-point column of the hit's first span.
/// Without the flag every hit line keeps its pinned four-field shape, on the
/// plain and the judged path alike.
#[test]
fn with_line_columns_appends_a_derived_citation_and_the_default_is_unchanged() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = directory.path().join("corpus.jsonl");
    // Six sentences, one per line, each its own chunk at `--chunk-chars 40`
    // (the target is below 160, so the 80-unit overlap prefix is off).  The
    // sixth sentence therefore starts at line 6, column 1.
    fs::write(
        &corpus,
        concat!(
            "{\"title\":\"Doc\",\"text\":\"Erste Zeile ist hier.\\nZweite Zeile ist hier.\\n",
            "Dritte Zeile ist hier.\\nVierte Zeile ist hier.\\nFünfte Zeile ist hier.\\n",
            "Sechste Zeile ist hier.\\n\"}\n",
        ),
    )
    .expect("corpus writes");
    let index = directory.path().join("lines.sqlite");
    let built = run(&[
        "build",
        "--input",
        corpus.to_str().expect("corpus path"),
        "--output",
        index.to_str().expect("index path"),
        "--chunk-chars",
        "40",
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    let index = index.to_str().expect("index path").to_owned();

    let plain = run(&["search", "--index", &index, "--query", "sechste"]);
    assert_eq!(plain.status.code(), Some(0), "{}", stderr(&plain));
    let plain_hit = stdout(&plain)
        .lines()
        .find(|line| line.starts_with("1\tdoc="))
        .expect("one hit line")
        .to_owned();
    assert_eq!(
        plain_hit.split('\t').count(),
        4,
        "the default hit keeps rank, doc, score and title only: {plain_hit:?}"
    );

    let cited = run(&[
        "search",
        "--index",
        &index,
        "--query",
        "sechste",
        "--with-line-columns",
    ]);
    assert_eq!(cited.status.code(), Some(0), "{}", stderr(&cited));
    let cited_hit = stdout(&cited)
        .lines()
        .find(|line| line.starts_with("1\tdoc="))
        .expect("one hit line")
        .to_owned();
    assert_eq!(
        cited_hit.split('\t').count(),
        5,
        "the citation is appended as one field: {cited_hit:?}"
    );
    assert!(
        cited_hit.ends_with("\t6:1"),
        "the sixth sentence starts on line 6, column 1: {cited_hit:?}"
    );

    // The judged path prints the same field after the title, and its default
    // shape (rank, doc, jev, fusion, title) is untouched.
    let judged_plain = run(&[
        "search", "--index", &index, "--query", "sechste", "--judge", "oracle",
    ]);
    assert_eq!(
        judged_plain.status.code(),
        Some(0),
        "{}",
        stderr(&judged_plain)
    );
    assert!(stdout(&judged_plain)
        .lines()
        .filter(|line| line.contains("\tdoc="))
        .all(|line| line.split('\t').count() == 5));

    let judged_cited = run(&[
        "search",
        "--index",
        &index,
        "--query",
        "sechste",
        "--judge",
        "oracle",
        "--with-line-columns",
    ]);
    assert_eq!(
        judged_cited.status.code(),
        Some(0),
        "{}",
        stderr(&judged_cited)
    );
    let judged_stdout = stdout(&judged_cited);
    let judged_lines: Vec<&str> = judged_stdout
        .lines()
        .filter(|line| line.contains("\tdoc="))
        .collect();
    assert!(!judged_lines.is_empty());
    assert!(judged_lines
        .iter()
        .all(|line| line.split('\t').count() == 6));
    assert_eq!(
        judged_lines
            .iter()
            .filter(|line| line.ends_with("\t6:1"))
            .count(),
        1,
        "the sixth sentence's candidate is cited once: {judged_lines:?}"
    );

    // Under `--json` the same derivation adds the fields to each hit; without
    // the flag the pinned nine-key hit shape is unchanged.
    let json_plain = run(&[
        "search", "--index", &index, "--query", "sechste", "--limit", "1", "--json",
    ]);
    assert_eq!(json_plain.status.code(), Some(0), "{}", stderr(&json_plain));
    let report: serde_json::Value =
        serde_json::from_str(stdout(&json_plain).trim()).expect("one JSON object");
    let hit = &report["hits"][0];
    assert!(
        hit.get("line").is_none() && hit.get("column").is_none(),
        "the default JSON hit carries no derived position: {hit}"
    );

    let json_cited = run(&[
        "search",
        "--index",
        &index,
        "--query",
        "sechste",
        "--limit",
        "1",
        "--with-line-columns",
        "--json",
    ]);
    assert_eq!(json_cited.status.code(), Some(0), "{}", stderr(&json_cited));
    let report: serde_json::Value =
        serde_json::from_str(stdout(&json_cited).trim()).expect("one JSON object");
    let hit = &report["hits"][0];
    assert_eq!(hit["line"], 6, "{hit}");
    assert_eq!(hit["column"], 1, "{hit}");
    assert_null_scores_and_source(hit);
}

/// The JSON hit's non-derived fields are still the documented null/score set.
fn assert_null_scores_and_source(hit: &serde_json::Value) {
    assert!(hit["jev_score"].is_null());
    assert!(hit["fusion_score"].is_null());
    assert!(hit["path"].is_null());
    assert!(hit["sha256"].is_null());
    assert!(hit["start_char"].is_i64());
    assert!(hit["end_char"].is_i64());
}

/// The `--json` report's key set, its request context and its null source
/// fields on a materialised index (which stores no `source_files` row).
#[test]
fn json_search_reports_the_documented_hit_shape() {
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

    let searched = run(&[
        "search",
        "--index",
        index.to_str().expect("index path"),
        "--query",
        "Straße",
        "--limit",
        "1",
        "--json",
    ]);
    assert_eq!(searched.status.code(), Some(0), "{}", stderr(&searched));
    let report: serde_json::Value =
        serde_json::from_str(stdout(&searched).trim()).expect("one JSON object");
    let mut report_keys: Vec<&str> = report
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    report_keys.sort_unstable();
    assert_eq!(
        report_keys,
        ["hits", "index", "judge", "limit", "mode", "profile"]
    );
    assert_eq!(report["mode"], "lexical");
    assert_eq!(report["judge"], "none");
    assert_eq!(report["limit"], 1);

    let hits = report["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    let hit = hits[0].as_object().expect("a hit object");
    let mut hit_keys: Vec<&str> = hit.keys().map(String::as_str).collect();
    hit_keys.sort_unstable();
    assert_eq!(
        hit_keys,
        [
            "document_id",
            "end_char",
            "fusion_score",
            "jev_score",
            "path",
            "score",
            "sha256",
            "start_char",
            "title"
        ]
    );
    assert!(hit["document_id"].is_i64());
    assert!(hit["title"].is_string());
    assert!(hit["score"].is_f64());
    assert!(hit["jev_score"].is_null());
    assert!(hit["fusion_score"].is_null());
    assert!(
        hit["path"].is_null(),
        "a materialised index has no path map"
    );
    assert!(hit["sha256"].is_null());
    let start = hit["start_char"].as_i64().expect("start_char");
    let end = hit["end_char"].as_i64().expect("end_char");
    assert!(start <= end, "start {start} end {end}");
}

/// The judged path carries non-null judge scores in the same shape.
#[test]
fn json_search_under_the_oracle_judge_carries_the_scores() {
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

    let searched = run(&[
        "search",
        "--index",
        index.to_str().expect("index path"),
        "--query",
        "Straße",
        "--limit",
        "1",
        "--judge",
        "oracle",
        "--json",
    ]);
    assert_eq!(searched.status.code(), Some(0), "{}", stderr(&searched));
    let report: serde_json::Value =
        serde_json::from_str(stdout(&searched).trim()).expect("one JSON object");
    assert_eq!(report["judge"], "oracle");
    let hit = &report["hits"][0];
    assert!(hit["jev_score"].is_f64(), "{hit}");
    assert!(hit["fusion_score"].is_f64(), "{hit}");
    assert!(hit["score"].is_f64(), "{hit}");
}

/// A contentless index supplies the `source_files` identity: the stored
/// relative path, its sha256 and the span-derived character range.
#[test]
fn json_search_on_a_contentless_index_cites_the_source_file() {
    use sag2::{CorpusIndex, Document, DocumentIdx, IndexOptions, Profile, RebuildPolicy};
    use sha2::{Digest, Sha256};

    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(&tree).expect("source tree");
    let source = tree.join("alpha.txt");
    fs::write(&source, "Alpha beta.").expect("source file");
    let index = directory.path().join("index.sqlite");
    let documents = [Document {
        title: "alpha.txt",
        text: "",
        path: Some("alpha.txt"),
        idx: DocumentIdx::Absent,
    }];
    CorpusIndex::open(
        &index,
        &documents,
        "json-fixture",
        IndexOptions {
            source_dir: Some(tree.clone()),
            profile: Profile::Sag2ZhV1,
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the contentless fixture");

    let searched = run(&[
        "search",
        "--index",
        index.to_str().expect("index path"),
        "--query",
        "alpha",
        "--source-dir",
        tree.to_str().expect("source tree path"),
        "--limit",
        "1",
        "--json",
    ]);
    assert_eq!(searched.status.code(), Some(0), "{}", stderr(&searched));
    let report: serde_json::Value =
        serde_json::from_str(stdout(&searched).trim()).expect("one JSON object");
    let hit = &report["hits"][0];
    assert_eq!(hit["path"], "alpha.txt");
    assert_eq!(hit["start_char"], 0);
    assert_eq!(hit["end_char"], 11);
    let digest = Sha256::digest(fs::read(&source).expect("source bytes"));
    let expected: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(hit["sha256"], expected);
}

/// The contentless citation branch reads the sha256-verified source at output
/// time (the branch that can fail with `SourceChanged`/`SourceIo`), so it is
/// exercised through the CLI, not only at library level.  The default text
/// keeps its pinned four-field shape.
#[test]
fn with_line_columns_cites_a_contentless_indexes_source_file() {
    use sag2::{CorpusIndex, Document, DocumentIdx, IndexOptions, Profile, RebuildPolicy};

    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(&tree).expect("source tree");
    fs::write(
        tree.join("doc.md"),
        "Erste Zeile ist hier.\nZweite Zeile ist hier.\n",
    )
    .expect("source file");
    let index = directory.path().join("index.sqlite");
    let documents = [Document {
        title: "doc",
        text: "",
        path: Some("doc.md"),
        idx: DocumentIdx::Absent,
    }];
    CorpusIndex::open(
        &index,
        &documents,
        "contentless-citation",
        IndexOptions {
            source_dir: Some(tree.clone()),
            profile: Profile::Sag2ZhV1,
            chunk_chars: 40,
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the contentless fixture");

    let plain = run(&[
        "search",
        "--index",
        index.to_str().expect("index path"),
        "--query",
        "zweite",
        "--source-dir",
        tree.to_str().expect("source tree path"),
    ]);
    assert_eq!(plain.status.code(), Some(0), "{}", stderr(&plain));
    let plain_stdout = stdout(&plain);
    let plain_hits: Vec<&str> = plain_stdout
        .lines()
        .filter(|line| line.contains("\tdoc="))
        .collect();
    assert_eq!(plain_hits.len(), 1, "{plain_hits:?}");
    assert_eq!(
        plain_hits[0].split('\t').count(),
        4,
        "the default hit keeps four fields: {:?}",
        plain_hits[0]
    );

    let cited = run(&[
        "search",
        "--index",
        index.to_str().expect("index path"),
        "--query",
        "zweite",
        "--source-dir",
        tree.to_str().expect("source tree path"),
        "--with-line-columns",
    ]);
    assert_eq!(cited.status.code(), Some(0), "{}", stderr(&cited));
    let cited_stdout = stdout(&cited);
    let cited_hits: Vec<&str> = cited_stdout
        .lines()
        .filter(|line| line.contains("\tdoc="))
        .collect();
    assert_eq!(cited_hits.len(), 1, "{cited_hits:?}");
    assert_eq!(
        cited_hits[0].split('\t').count(),
        5,
        "the citation is appended as one field: {:?}",
        cited_hits[0]
    );
    assert!(
        cited_hits[0].ends_with("\t2:1"),
        "the second sentence starts on line 2, column 1: {:?}",
        cited_hits[0]
    );
}

/// `--chunk-profile tables` reaches the built rows: the header repeats in each
/// row batch and the policy is recorded in the signature, so an opt-in index is
/// never mistaken for the certified layout.
#[test]
fn chunk_profile_tables_builds_row_chunks_and_signs_the_policy() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = directory.path().join("corpus.jsonl");
    let row = serde_json::json!({
        "title": "Guide",
        "text": "# Guide\nIntro.\n\n| Name | Value |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |\n| gamma | 3 |\n\nTail.\n",
        "path": "guide.md",
    });
    fs::write(&corpus, format!("{row}\n")).expect("corpus writes");
    let index = directory.path().join("tables.sqlite");
    let built = run(&[
        "build",
        "--input",
        corpus.to_str().expect("corpus path"),
        "--output",
        index.to_str().expect("index path"),
        "--chunk-chars",
        "40",
        "--chunk-profile",
        "tables",
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));

    let db = rusqlite::Connection::open(&index).expect("open index");
    let signature: String = db
        .query_row("SELECT signature FROM metadata", [], |row| row.get(0))
        .expect("signature");
    assert!(
        signature.contains("desktop-sentences-v1+tables"),
        "the signature records the opt-in policy: {signature}"
    );
    let contents: Vec<String> = db
        .prepare("SELECT content FROM chunks ORDER BY id")
        .expect("statement")
        .query_map([], |row| row.get(0))
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("values");
    for row in ["| alpha | 1 |", "| beta | 2 |", "| gamma | 3 |"] {
        assert!(
            contents.contains(&format!("| Name | Value |\n{row}")),
            "missing a row batch for {row:?} in {contents:?}"
        );
    }
}

/// The new flag's empty value is the certified default: the signature is the
/// one the pre-flag builder wrote (pinned by `sag2_index::signature`) and the
/// artifact is byte-identical to a build that does not pass the flag at all.
#[test]
fn a_default_build_keeps_the_certified_signature_and_bytes() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = write_corpus(directory.path());
    let plain = directory.path().join("plain.sqlite");
    let empty = directory.path().join("empty.sqlite");
    for (output, extra) in [(&plain, None), (&empty, Some(""))] {
        let mut arguments = vec![
            "build",
            "--input",
            &corpus,
            "--output",
            output.to_str().expect("index path"),
        ];
        if let Some(value) = extra {
            arguments.extend(["--chunk-profile", value]);
        }
        let built = run(&arguments);
        assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    }

    let read_signature = |path: &Path| {
        let db = rusqlite::Connection::open(path).expect("open index");
        db.query_row("SELECT signature FROM metadata", [], |row| {
            row.get::<_, String>(0)
        })
        .expect("signature")
    };
    let plain_signature = read_signature(&plain);
    assert_eq!(plain_signature, read_signature(&empty));
    let fields: serde_json::Value =
        serde_json::from_str(&plain_signature).expect("the signature is JSON");
    let fingerprint = fields[0].as_str().expect("the fingerprint is first");
    assert_eq!(
        plain_signature,
        sag2_index::signature(fingerprint, 2200, None),
        "the CLI default is the certified chunking.py layout"
    );
    assert!(
        !plain_signature.contains('+'),
        "no opt-in suffix on the default: {plain_signature}"
    );
    assert_eq!(
        fs::read(&plain).expect("the default artifact"),
        fs::read(&empty).expect("the empty-spec artifact"),
        "an empty --chunk-profile must write the same bytes as no flag"
    );
}

/// An unknown token is a usage failure (exit 3) that names the accepted values
/// and never creates the output.
#[test]
fn an_unknown_chunk_profile_is_refused() {
    let directory = tempfile::tempdir().expect("temp dir");
    let corpus = write_corpus(directory.path());
    let index = directory.path().join("refused.sqlite");
    let refused = run(&[
        "build",
        "--input",
        &corpus,
        "--output",
        index.to_str().expect("index path"),
        "--chunk-profile",
        "tables,wat",
    ]);
    assert_eq!(refused.status.code(), Some(3));
    let message = stderr(&refused);
    for expected in [
        "unknown value \"wat\"",
        "accepted values: tables, formulas, bounded, resources, structured, all",
    ] {
        assert!(
            message.contains(expected),
            "missing {expected:?} in:\n{message}"
        );
    }
    assert!(
        !index.exists(),
        "the usage failure happens before the output is created"
    );
}

/// `build --source-dir` writes the contentless layout: `source_files` carries
/// the provenance, the chunk text is not stored, and `read`/`grep`/`search`
/// work on the result with the same tree.  Without the flag the build stays
/// materialised.  The stored tree round-trips through `open_recorded`, and a
/// missing or non-directory `--source-dir` is refused before the build.
#[test]
fn build_with_source_dir_makes_a_contentless_index_the_file_tools_can_read() {
    use sha2::{Digest, Sha256};

    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(&tree).expect("source tree");
    let body = "Erste Zeile ist hier.\nZweite Zeile ist hier.\n";
    fs::write(tree.join("doc.md"), body).expect("source file");
    let input = tree.to_str().expect("tree path");
    let index = directory.path().join("contentless.sqlite");
    let path = index.to_str().expect("index path");

    let built = run(&[
        "build",
        "--input",
        input,
        "--output",
        path,
        "--chunk-chars",
        "40",
        "--source-dir",
        input,
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    assert!(
        stdout(&built).contains("documents:   1"),
        "{}",
        stdout(&built)
    );

    let db = rusqlite::Connection::open(&index).expect("open index");
    let source_files: i64 = db
        .query_row("SELECT COUNT(*) FROM source_files", [], |row| row.get(0))
        .expect("source_files");
    assert_eq!(source_files, 1);
    let full_docs: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('chunks') WHERE name='full_doc'",
            [],
            |row| row.get(0),
        )
        .expect("chunk columns");
    assert_eq!(
        full_docs, 0,
        "the contentless chunks table stores no full_doc"
    );
    drop(db);

    let read = run(&[
        "read",
        "--index",
        path,
        "--path",
        "doc.md",
        "--source-dir",
        input,
    ]);
    assert_eq!(read.status.code(), Some(0), "{}", stderr(&read));
    assert_eq!(stdout(&read), body);

    let grep = run(&[
        "grep",
        "--index",
        path,
        "--query",
        "zweite",
        "--source-dir",
        input,
    ]);
    assert_eq!(grep.status.code(), Some(0), "{}", stderr(&grep));
    let grep_stdout = stdout(&grep);
    assert!(grep_stdout.contains("doc.md"), "{grep_stdout}");
    assert!(grep_stdout.contains("Zweite Zeile"), "{grep_stdout}");

    let searched = run(&[
        "search",
        "--index",
        path,
        "--query",
        "zweite",
        "--source-dir",
        input,
        "--with-line-columns",
        "--json",
    ]);
    assert_eq!(searched.status.code(), Some(0), "{}", stderr(&searched));
    let report: serde_json::Value =
        serde_json::from_str(stdout(&searched).trim()).expect("one JSON object");
    let hit = &report["hits"][0];
    assert_eq!(hit["path"], "doc.md");
    let digest = Sha256::digest(body.as_bytes());
    let expected: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(hit["sha256"], expected);
    assert_eq!(hit["line"], 2);
    assert_eq!(hit["column"], 1);

    let opened = sag2::open_recorded(
        &index,
        None,
        sag2::QueryOptions {
            source_dir: Some(tree.clone()),
            ..sag2::QueryOptions::default()
        },
    )
    .expect("the stored source dir opens the index");
    let resolved = fs::canonicalize(&tree).expect("canonical source tree");
    assert_eq!(opened.source_dir(), Some(resolved.as_path()));
    // The signature is JSON text: a raw `contains` of a Windows path can never
    // match, because its backslashes are escaped there.  Compare the element.
    let recorded: serde_json::Value =
        serde_json::from_str(opened.signature()).expect("the signature is JSON");
    assert!(
        recorded.as_array().is_some_and(|parts| parts
            .iter()
            .any(|part| part.as_str() == Some(resolved.to_str().expect("utf-8 tree")))),
        "the signature records the resolved tree: {recorded}"
    );

    let materialised = directory.path().join("materialised.sqlite");
    let default = run(&[
        "build",
        "--input",
        input,
        "--output",
        materialised.to_str().expect("index path"),
    ]);
    assert_eq!(default.status.code(), Some(0), "{}", stderr(&default));
    let db = rusqlite::Connection::open(&materialised).expect("open index");
    let has_source_files: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name='source_files'",
            [],
            |row| row.get(0),
        )
        .expect("sqlite_master");
    assert_eq!(has_source_files, 0, "a default build stays materialised");
    drop(db);
    let opened = sag2::open_recorded(&materialised, None, sag2::QueryOptions::default())
        .expect("the materialised index opens without a source tree");
    assert_eq!(opened.source_dir(), None);

    let missing = directory.path().join("missing");
    let refused = run(&[
        "build",
        "--input",
        input,
        "--output",
        directory
            .path()
            .join("missing-refused.sqlite")
            .to_str()
            .expect("index path"),
        "--source-dir",
        missing.to_str().expect("missing path"),
    ]);
    assert_eq!(refused.status.code(), Some(3));
    assert!(
        stderr(&refused).contains("--source-dir: cannot read"),
        "{}",
        stderr(&refused)
    );

    let not_a_directory = directory.path().join("file.txt");
    fs::write(&not_a_directory, "not a tree").expect("plain file");
    let refused = run(&[
        "build",
        "--input",
        input,
        "--output",
        directory
            .path()
            .join("file-refused.sqlite")
            .to_str()
            .expect("index path"),
        "--source-dir",
        not_a_directory.to_str().expect("file path"),
    ]);
    assert_eq!(refused.status.code(), Some(3));
    assert!(
        stderr(&refused).contains("--source-dir needs a directory"),
        "{}",
        stderr(&refused)
    );
}

/// Write a small directory corpus the CLI can index and update.
fn write_incremental_tree(tree: &Path, files: &[(&str, &str)]) {
    for (name, contents) in files {
        fs::write(tree.join(name), contents).expect("source file");
    }
}

#[test]
fn build_incremental_then_update_round_trips() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(&tree).expect("source tree");
    write_incremental_tree(
        &tree,
        &[
            ("alpha.md", "alpha shared orchard\n"),
            ("bravo.md", "bravo shared meadow\n"),
            ("charlie.md", "charlie shared river\n"),
        ],
    );
    let index = directory.path().join("index.sqlite");
    let index_path = index.to_str().expect("index path");
    let tree_path = tree.to_str().expect("source tree path");

    let built = run(&[
        "build",
        "--incremental",
        "--input",
        tree_path,
        "--output",
        index_path,
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    let built_stdout = stdout(&built);
    for expected in ["incremental: true", "documents:   3", "action:      Built"] {
        assert!(
            built_stdout.contains(expected),
            "missing {expected:?} in:\n{built_stdout}"
        );
    }

    // Modify one, delete one, add one.
    fs::write(tree.join("bravo.md"), "bravo shared meadow lantern\n").expect("modify bravo");
    fs::remove_file(tree.join("charlie.md")).expect("delete charlie");
    fs::write(tree.join("delta.md"), "delta shared lantern\n").expect("add delta");

    let updated = run(&["update", "--index", index_path, "--input", tree_path]);
    assert_eq!(updated.status.code(), Some(0), "{}", stderr(&updated));
    let updated_stdout = stdout(&updated);
    for expected in [
        "documents:   3",
        "chunks:      3",
        "added:       1",
        "updated:     1",
        "removed:     1",
        "unchanged:   1",
    ] {
        assert!(
            updated_stdout.contains(expected),
            "missing {expected:?} in:\n{updated_stdout}"
        );
    }

    // The search reads the updated corpus: `lantern` is in bravo and delta,
    // and the deleted file's `river` is gone.
    let lantern = run(&[
        "search",
        "--index",
        index_path,
        "--query",
        "lantern",
        "--source-dir",
        tree_path,
    ]);
    assert_eq!(lantern.status.code(), Some(0), "{}", stderr(&lantern));
    assert!(
        stdout(&lantern).contains("hits:       2"),
        "{}",
        stdout(&lantern)
    );
    let river = run(&[
        "search",
        "--index",
        index_path,
        "--query",
        "river",
        "--source-dir",
        tree_path,
    ]);
    assert_eq!(river.status.code(), Some(0), "{}", stderr(&river));
    assert!(
        stdout(&river).contains("hits:       0"),
        "{}",
        stdout(&river)
    );

    // The update rewrote the signature the same tree produces, so building
    // again is a reuse, not a rebuild.
    let again = run(&[
        "build",
        "--incremental",
        "--input",
        tree_path,
        "--output",
        index_path,
    ]);
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
    assert!(
        stdout(&again).contains("action:      Reused"),
        "the updated signature must match a build of the same tree:\n{}",
        stdout(&again)
    );
    assert!(
        !stdout(&again).contains("rebuilt:"),
        "no rebuild reason expected:\n{}",
        stdout(&again)
    );
}

#[test]
fn an_incremental_build_rebuilds_a_non_deletable_contentless_index() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(&tree).expect("source tree");
    write_incremental_tree(&tree, &[("alpha.md", "alpha shared orchard\n")]);
    let index = directory.path().join("index.sqlite");
    let index_path = index.to_str().expect("index path");
    let tree_path = tree.to_str().expect("source tree path");

    fn chunk_fts_sql(path: &str) -> String {
        rusqlite::Connection::open(path)
            .expect("open the index")
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='chunk_fts'",
                [],
                |row| row.get::<_, String>(0),
            )
            .expect("read the chunk_fts DDL")
    }

    // A contentless artifact built without `--incremental`: its signature is
    // the one `--incremental` writes, but chunk_fts cannot delete a row by
    // rowid, so the update is refused.
    let built = run(&[
        "build",
        "--input",
        tree_path,
        "--output",
        index_path,
        "--source-dir",
        tree_path,
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    assert!(!chunk_fts_sql(index_path).contains("contentless_delete=1"));
    let refused = run(&["update", "--index", index_path, "--input", tree_path]);
    assert_eq!(refused.status.code(), Some(3), "{}", stdout(&refused));
    assert!(
        stderr(&refused).contains("not an opt-in incremental index"),
        "{}",
        stderr(&refused)
    );

    // The equal signature must not mean reuse: only a rebuilt virtual table
    // can gain `contentless_delete=1`.
    let rebuilt = run(&[
        "build",
        "--incremental",
        "--input",
        tree_path,
        "--output",
        index_path,
    ]);
    assert_eq!(rebuilt.status.code(), Some(0), "{}", stderr(&rebuilt));
    let rebuilt_stdout = stdout(&rebuilt);
    for expected in [
        "incremental: true",
        "action:      Rebuilt",
        "rebuilt:     IncrementalSchema",
    ] {
        assert!(
            rebuilt_stdout.contains(expected),
            "missing {expected:?} in:\n{rebuilt_stdout}"
        );
    }
    assert!(
        chunk_fts_sql(index_path).contains("contentless_delete=1"),
        "the rebuilt artifact must be deletable by rowid"
    );

    // The rebuilt artifact is updatable without repeating any flag.
    let updated = run(&["update", "--index", index_path, "--input", tree_path]);
    assert_eq!(updated.status.code(), Some(0), "{}", stderr(&updated));
    assert!(
        stdout(&updated).contains("unchanged:   1"),
        "{}",
        stdout(&updated)
    );
}

#[test]
fn update_uses_the_stored_chunk_profile() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(&tree).expect("source tree");
    write_incremental_tree(&tree, &[("alpha.md", "alpha shared orchard\n")]);
    let index = directory.path().join("index.sqlite");
    let index_path = index.to_str().expect("index path");
    let tree_path = tree.to_str().expect("source tree path");

    let built = run(&[
        "build",
        "--incremental",
        "--chunk-profile",
        "tables",
        "--input",
        tree_path,
        "--output",
        index_path,
    ]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));

    // No flag: the update must use the profile the signature records.
    fs::write(tree.join("alpha.md"), "alpha shared orchard lantern\n").expect("modify alpha");
    let updated = run(&["update", "--index", index_path, "--input", tree_path]);
    assert_eq!(updated.status.code(), Some(0), "{}", stderr(&updated));
    assert!(
        stdout(&updated).contains("updated:     1"),
        "{}",
        stdout(&updated)
    );

    // Repeating the stored value explicitly is the same layout.
    fs::write(
        tree.join("alpha.md"),
        "alpha shared orchard lantern meadow\n",
    )
    .expect("modify alpha again");
    let updated = run(&[
        "update",
        "--index",
        index_path,
        "--input",
        tree_path,
        "--chunk-profile",
        "tables",
    ]);
    assert_eq!(updated.status.code(), Some(0), "{}", stderr(&updated));

    // Another explicit profile is refused, naming the stored and requested
    // policy so the caller can repeat the build's value.
    let refused = run(&[
        "update",
        "--index",
        index_path,
        "--input",
        tree_path,
        "--chunk-profile",
        "formulas",
    ]);
    assert_eq!(refused.status.code(), Some(3), "{}", stdout(&refused));
    let message = stderr(&refused);
    for expected in [
        "chunk_policy",
        "desktop-sentences-v1+tables",
        "desktop-sentences-v1+formulas",
    ] {
        assert!(
            message.contains(expected),
            "missing {expected:?} in:\n{message}"
        );
    }
}

#[test]
fn update_refuses_a_non_incremental_index_and_a_file_input() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(&tree).expect("source tree");
    write_incremental_tree(&tree, &[("alpha.md", "alpha shared orchard\n")]);
    let index = directory.path().join("materialised.sqlite");
    let index_path = index.to_str().expect("index path");
    let tree_path = tree.to_str().expect("source tree path");
    // A plain directory build is the materialised layout: no source_files and
    // no contentless_delete, so it cannot be updated in place.
    let built = run(&["build", "--input", tree_path, "--output", index_path]);
    assert_eq!(built.status.code(), Some(0), "{}", stderr(&built));
    let refused = run(&["update", "--index", index_path, "--input", tree_path]);
    assert_eq!(refused.status.code(), Some(3), "{}", stdout(&refused));
    assert!(
        stderr(&refused).contains("not an opt-in incremental index"),
        "{}",
        stderr(&refused)
    );

    let file = tree.join("alpha.md");
    let refused = run(&[
        "update",
        "--index",
        index_path,
        "--input",
        file.to_str().expect("file path"),
    ]);
    assert_eq!(refused.status.code(), Some(3));
    assert!(
        stderr(&refused).contains("is not a directory"),
        "{}",
        stderr(&refused)
    );

    // `--incremental` is a directory-only, unfiltered mode.
    let jsonl = directory.path().join("corpus.jsonl");
    fs::write(&jsonl, "{\"title\":\"doc\",\"text\":\"body\"}\n").expect("jsonl corpus");
    let refused = run(&[
        "build",
        "--incremental",
        "--input",
        jsonl.to_str().expect("corpus path"),
        "--output",
        directory
            .path()
            .join("other.sqlite")
            .to_str()
            .expect("path"),
    ]);
    assert_eq!(refused.status.code(), Some(3));
    assert!(
        stderr(&refused).contains("needs a directory --input"),
        "{}",
        stderr(&refused)
    );
    let refused = run(&[
        "build",
        "--incremental",
        "--walk-policy",
        "--input",
        tree_path,
        "--output",
        directory
            .path()
            .join("other.sqlite")
            .to_str()
            .expect("path"),
    ]);
    assert_eq!(refused.status.code(), Some(3));
    assert!(
        stderr(&refused).contains("cannot be combined"),
        "{}",
        stderr(&refused)
    );

    // `--incremental` reads the tree from `--input`; an explicit `--source-dir`
    // must be refused, not silently ignored.
    let conflict = directory.path().join("conflict.sqlite");
    let refused = run(&[
        "build",
        "--incremental",
        "--source-dir",
        tree_path,
        "--input",
        tree_path,
        "--output",
        conflict.to_str().expect("path"),
    ]);
    assert_eq!(refused.status.code(), Some(3), "{}", stdout(&refused));
    let message = stderr(&refused);
    assert!(
        message.contains("--incremental and --source-dir cannot be combined"),
        "{}",
        message
    );
    assert!(
        message.contains("from --input"),
        "the refusal must say where the tree comes from:\n{message}"
    );
    assert!(
        !conflict.exists(),
        "a refused build must not create the output"
    );
}
