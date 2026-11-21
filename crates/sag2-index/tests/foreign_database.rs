//! `--output notes.db` must not turn someone else's SQLite file into an index
//! (audit 2026-11-21, F5).
//!
//! The build creates its tables with `CREATE TABLE IF NOT EXISTS` and replaces
//! every `metadata` row, so pointing it at an unrelated database added a whole
//! index inside the user's file and could overwrite a same-shaped `metadata`
//! table.  A database holding tables outside the sag2 schema is refused unless
//! [`IndexOptions::force`] (`--force`) says to write there deliberately.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use rusqlite::Connection;
use sag2_index::{CorpusIndex, Document, IndexOptions, OpenAction, OpenError, RebuildPolicy};

fn documents() -> Vec<Document<'static>> {
    vec![
        Document {
            title: "Alpha",
            text: "alpha beta gamma delta",
            path: None,
            idx: None,
        },
        Document {
            title: "Beta",
            text: "alpha alpha beta gamma",
            path: None,
            idx: None,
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
