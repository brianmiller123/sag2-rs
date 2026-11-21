//! `--output notes.db` must not turn someone else's SQLite file into an index
//! (audit 2026-11-21, F5).
//!
//! The build creates its tables with `CREATE TABLE IF NOT EXISTS` and replaces
//! every `metadata` row, so pointing it at an unrelated database added a whole
//! index inside the user's file and could overwrite a same-shaped `metadata`
//! table.  Ownership is then proved **positively** — sag2 tables only, the core
//! schema present, the columns this build writes — so a user database whose
//! only table is called `metadata` (or `chunks`) is refused, not accepted
//! because every name it has is a sag2 name.  A hot journal hides the table
//! list from `inspect`, so that case is decided on a recovered private copy;
//! either way the file is left byte-identical unless
//! [`IndexOptions::force`] (`--force`) says to write there deliberately.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sag2_index::{CorpusIndex, Document, IndexOptions, OpenAction, OpenError, RebuildPolicy};

/// SQLite's rollback-journal magic (`pager.c`): a journal whose first byte is
/// non-zero is hot to SQLite's one-byte test.
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

fn journal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-journal");
    PathBuf::from(name)
}

fn documents() -> Vec<Document<'static>> {
    vec![
        Document {
            title: "Alpha",
            text: "alpha beta gamma delta",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
        Document {
            title: "Beta",
            text: "alpha alpha beta gamma",
            path: None,
            idx: sag2_index::DocumentIdx::Absent,
        },
    ]
}

fn options(rebuild: RebuildPolicy) -> IndexOptions {
    IndexOptions {
        rebuild,
        ..IndexOptions::default()
    }
}

/// The user's database: unrelated rows, plus a table named and shaped like the
/// one the build replaces, so the refusal is shown to protect real rows.
fn foreign_database(path: &Path) {
    let db = Connection::open(path).expect("create the foreign database");
    db.execute_batch(
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
         INSERT INTO notes VALUES (1, 'keep me');
         CREATE TABLE metadata (signature TEXT NOT NULL);
         INSERT INTO metadata VALUES ('notes signature');",
    )
    .expect("the foreign schema");
}

#[test]
fn a_foreign_database_is_refused_and_left_byte_identical() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("notes.db");
    foreign_database(&path);
    let before = fs::read(&path).expect("the database bytes");

    let error = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect_err("a foreign database is not an index output");
    match &error {
        // `metadata` is part of the sag2 schema, so the foreign table named is
        // the one that proves this is someone else's database; the same-shaped
        // `metadata` row is what the refusal protects.
        OpenError::NotAnIndex { tables } => assert_eq!(tables, &["notes".to_owned()]),
        other => panic!("unexpected error: {other}"),
    }
    let message = error.to_string();
    assert!(
        message.contains("--force") && message.contains("notes"),
        "the refusal must name the override and the cause: {message}"
    );

    // Nothing was created, dropped or replaced: the file is byte for byte the
    // one the user had.
    assert_eq!(
        fs::read(&path).expect("the database bytes after the refusal"),
        before,
        "a refused build must not touch the database"
    );

    let db = Connection::open(&path).expect("reopen the foreign database");
    let body: String = db
        .query_row("SELECT body FROM notes", [], |row| row.get(0))
        .expect("the user's row");
    assert_eq!(body, "keep me");
    let signature: String = db
        .query_row("SELECT signature FROM metadata", [], |row| row.get(0))
        .expect("the same-shaped metadata row");
    assert_eq!(signature, "notes signature");
}

#[test]
fn a_plain_sqlite_file_is_refused_before_the_first_write() {
    // No `metadata` row at all: the decision table says "build", which is the
    // case the old code accepted and turned into an index inside `notes.db`.
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("notes.db");
    {
        let db = Connection::open(&path).expect("create the database");
        db.execute_batch(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             INSERT INTO notes VALUES (7, 'seven');",
        )
        .expect("the foreign schema");
    }
    let before = fs::read(&path).expect("the database bytes");

    match CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        IndexOptions::default(),
    ) {
        Err(OpenError::NotAnIndex { tables }) => assert_eq!(tables, vec!["notes".to_owned()]),
        Err(other) => panic!("unexpected error: {other}"),
        Ok((_, outcome)) => panic!("a plain SQLite file must be refused, got {outcome:?}"),
    }
    assert_eq!(
        fs::read(&path).expect("the database bytes after the refusal"),
        before,
        "a refused build must not create a single table"
    );
}

#[test]
fn the_force_flag_adds_the_index_to_the_foreign_database() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("notes.db");
    {
        let db = Connection::open(&path).expect("create the database");
        db.execute_batch(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             INSERT INTO notes VALUES (1, 'keep me');",
        )
        .expect("the foreign schema");
    }

    let force = IndexOptions {
        force: true,
        ..options(RebuildPolicy::OnCorpusChange)
    };
    let (index, outcome) = CorpusIndex::open(&path, &documents(), "corpus-fingerprint", force)
        .expect("--force accepts the foreign database");
    assert_eq!(outcome.action, OpenAction::Built);
    assert!(!index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("the forced index answers")
        .is_empty());
    drop(index);

    let db = Connection::open(&path).expect("reopen the forced index");
    let body: String = db
        .query_row("SELECT body FROM notes", [], |row| row.get(0))
        .expect("the user's row survives");
    assert_eq!(body, "keep me");
    let signature: String = db
        .query_row("SELECT signature FROM metadata", [], |row| row.get(0))
        .expect("the index wrote its signature");
    assert!(
        signature.contains("corpus-fingerprint"),
        "the index replaced the metadata row: {signature}"
    );
}

/// The user's database with **only** a table that carries a sag2 name.
///
/// Every name here is a sag2 name, so an exclusion-by-name check finds nothing
/// foreign and the old guard let the build run: `DELETE FROM metadata` replaced
/// the user's row.  The positive check refuses it.
fn lone_metadata(path: &Path) {
    let db = Connection::open(path).expect("create the user's database");
    db.execute_batch(
        "CREATE TABLE metadata (signature TEXT NOT NULL);
         INSERT INTO metadata VALUES ('my own signature');",
    )
    .expect("the user's schema");
}

/// Assert the user's row is still exactly what they wrote.
fn assert_user_row_intact(path: &Path, select: &str, expected: &str) {
    let db = Connection::open(path).expect("reopen the user's database");
    let found: String = db
        .query_row(select, [], |row| row.get(0))
        .expect("the user's row");
    assert_eq!(found, expected);
}

#[test]
fn a_lone_sag2_named_table_is_not_an_index() {
    // Every name here is a sag2 name, so an exclusion-by-name check finds
    // nothing foreign and the old guard let the build run: `DELETE FROM
    // metadata` replaced the user's row.  The positive check refuses both
    // shapes because neither is *positively* an index (no core schema).
    for (table, create, select) in [
        (
            "metadata",
            "CREATE TABLE metadata (signature TEXT NOT NULL);
             INSERT INTO metadata VALUES ('my own signature');",
            "SELECT signature FROM metadata",
        ),
        (
            "chunks",
            "CREATE TABLE chunks (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             INSERT INTO chunks VALUES (1, 'keep me');",
            "SELECT body FROM chunks",
        ),
    ] {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("user.db");
        {
            let db = Connection::open(&path).expect("create the user's database");
            db.execute_batch(create).expect("the user's schema");
        }
        let before = fs::read(&path).expect("the database bytes");

        match CorpusIndex::open(
            &path,
            &documents(),
            "corpus-fingerprint",
            // `Always` reaches the ownership check for both shapes; under
            // `OnCorpusChange` a lone `chunks` table is refused one step
            // earlier (`ForeignDatabase`, no `metadata` row) instead.
            options(RebuildPolicy::Always),
        ) {
            Err(OpenError::NotAnIndex { tables }) => {
                assert_eq!(tables, vec![table.to_owned()], "a lone {table} table")
            }
            Err(other) => panic!("unexpected error: {other}"),
            Ok((_, outcome)) => panic!("a lone {table} table must be refused, got {outcome:?}"),
        }

        assert_eq!(
            fs::read(&path).expect("the database bytes after the refusal"),
            before,
            "a refused build must not touch the database"
        );
        let expected = if table == "metadata" {
            "my own signature"
        } else {
            "keep me"
        };
        assert_user_row_intact(&path, select, expected);
    }
}

#[test]
fn a_hot_journal_does_not_hide_a_foreign_database() {
    // `inspect` cannot read a hot file's tables, and rolling the journal back
    // is a write the refusal must not perform on someone else's file.  The
    // verdict is taken on a private recovered copy instead, so the original
    // stays byte-identical with its journal.
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("user.db");
    lone_metadata(&path);
    let journal = journal_path(&path);
    fs::write(&journal, JOURNAL_MAGIC).expect("write the hot journal");
    let database_before = fs::read(&path).expect("the database bytes");
    let journal_before = fs::read(&journal).expect("the journal bytes");

    match CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    ) {
        Err(OpenError::NotAnIndex { tables }) => assert_eq!(tables, vec!["metadata".to_owned()]),
        Err(other) => panic!("unexpected error: {other}"),
        Ok((_, outcome)) => panic!("a hot foreign database must be refused, got {outcome:?}"),
    }

    assert_eq!(
        fs::read(&path).expect("the database bytes after the refusal"),
        database_before,
        "a refused build must not roll the user's journal back"
    );
    assert_eq!(
        fs::read(&journal).expect("the journal after the refusal"),
        journal_before,
        "a refused build must not touch the journal"
    );
    assert_user_row_intact(&path, "SELECT signature FROM metadata", "my own signature");
}

#[test]
fn an_index_this_build_wrote_is_not_refused() {
    // The positive check must accept the schema it wrote: same corpus, another
    // fingerprint is a rebuild decision, and the file passes ownership.
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (first, _) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("build the index");
    drop(first);

    let (index, outcome) = CorpusIndex::open(
        &path,
        &documents(),
        "another-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("an index this build wrote is not a foreign database");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    assert!(!index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("the rebuilt index answers")
        .is_empty());
}
