//! `--output notes.db` must not turn someone else's SQLite file into an index
//! (audit 2026-11-21, F5).
//!
//! The build recreates its tables and replaces the `metadata` row, so pointing
//! it at an unrelated database added a whole index inside the user's file and
//! could overwrite a same-shaped `metadata` table.  Ownership is then proved
//! **positively**, and the three outcomes are distinct:
//!
//! * a table that is neither a sag2 table nor SQLite's own bookkeeping
//!   (`sqlite_*`, which `ANALYZE` writes) means a foreign database — refused,
//!   byte-identical, unless [`IndexOptions::force`] (`--force`) says otherwise;
//! * sag2 names without proven provenance is the accidental shape — a user
//!   table called `metadata`, or four forged tables — refused the same way.
//!   The signature *shape* is proof only on a file that still has the four core
//!   tables; a missing core table needs this build's `format_version`;
//! * a proven index whose tables drifted from this build's schema (a renamed or
//!   dropped column, or a missing core table the `format_version` row still
//!   proves) is rebuilt rather than refused: it is this build's data, and
//!   `--force` is for other people's.
//!
//! A file with no tables is an empty database and is accepted.  A hot journal
//! hides the table list from `inspect`, so that case is decided on a recovered
//! private copy; either way the file is left byte-identical unless
//! [`IndexOptions::force`] says to write there deliberately.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sag2_index::{
    CorpusIndex, Document, IndexOptions, OpenAction, OpenError, RebuildPolicy, RebuildReason,
};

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

/// A lone `metadata` table with a **well-formed** signature is still foreign.
///
/// The signature's *shape* is all `["a",1,1,null,"b"]` reproduces, and it costs
/// 18 bytes.  It proves origin only when the file also carries the four core
/// tables (the ownership check's rule), so with `metadata` alone this is
/// someone else's table that happens to look signed: a build must refuse it
/// rather than replace the row.
#[test]
fn a_lone_metadata_table_with_a_signature_shape_is_refused() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("user.db");
    let stored = r#"["a",1,1,null,"b"]"#;
    {
        let db = Connection::open(&path).expect("create the user's database");
        db.execute_batch(&format!(
            "CREATE TABLE metadata (signature TEXT NOT NULL);
             INSERT INTO metadata VALUES ('{stored}');"
        ))
        .expect("the user's schema");
    }
    let before = fs::read(&path).expect("the database bytes");

    match CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    ) {
        Err(OpenError::NotAnIndex { tables }) => {
            assert_eq!(tables, vec!["metadata".to_owned()])
        }
        Err(other) => panic!("unexpected error: {other}"),
        Ok((_, outcome)) => panic!(
            "a signature shape without the core tables must not prove ownership, got {outcome:?}"
        ),
    }

    assert_eq!(
        fs::read(&path).expect("the database bytes after the refusal"),
        before,
        "a refused build must not touch the user's database"
    );
    assert_user_row_intact(&path, "SELECT signature FROM metadata", stored);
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

/// A real index that was `ANALYZE`d carries `sqlite_stat1`.
///
/// SQLite reserves the `sqlite_` prefix for its own tables, so that table is
/// bookkeeping, not a foreign table: the index must keep opening (and keep being
/// rebuildable) after an external tool runs `ANALYZE` or `PRAGMA optimize` on
/// it.  Before the allowlist accepted `sqlite_*`, the file was refused as
/// "a SQLite database this build does not own: sqlite_stat1".
#[test]
fn an_analyzed_index_opens_and_rebuilds_normally() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (built, _) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("build the index");
    drop(built);
    {
        let db = Connection::open(&path).expect("reopen the index");
        db.execute_batch("ANALYZE").expect("analyze the index");
        let tables: Vec<String> = db
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")
            .expect("read the schema")
            .query_map([], |row| row.get(0))
            .expect("read the schema")
            .collect::<Result<_, _>>()
            .expect("read the schema");
        assert!(
            tables.iter().any(|name| name == "sqlite_stat1"),
            "ANALYZE must have written sqlite_stat1: {tables:?}"
        );
    }

    // Reuse: the analyzer's table does not make the file foreign.
    let (index, outcome) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("an analyzed index is still this build's");
    assert_eq!(outcome.action, OpenAction::Reused);
    assert!(!index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("the analyzed index answers")
        .is_empty());
    drop(index);

    // Rebuild: another corpus must still be allowed to rewrite it.
    let (index, outcome) = CorpusIndex::open(
        &path,
        &documents(),
        "another-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("an analyzed index is rebuildable");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    assert!(!index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("the rebuilt index answers")
        .is_empty());
}

/// A sag2 index whose schema drifted is repaired by a rebuild.
///
/// The signature still matches, so the decision table says `Reuse` — which
/// cannot work, because the reader would fail on the missing column.  The file
/// proves it is this build's (its signature has the signature shape and its
/// provenance is this build's), so the drift is *ours*: rebuilding recreates
/// every table, and `--force` stays reserved for other people's databases.
#[test]
fn a_drifted_index_rebuilds_without_force() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (built, _) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("build the index");
    drop(built);
    {
        // A renamed column is the drift an upgraded build's schema change can
        // leave behind; SQLite keeps the old table otherwise.
        let db = Connection::open(&path).expect("reopen the index");
        db.execute_batch("ALTER TABLE chunks RENAME COLUMN content TO body_text")
            .expect("drift the chunks schema");
    }

    match sag2_index::open(
        &path,
        &options(RebuildPolicy::OnCorpusChange),
        "corpus-fingerprint",
    ) {
        Err(OpenError::SchemaDrift { tables }) => assert_eq!(tables, vec!["chunks".to_owned()]),
        Err(other) => panic!("unexpected error: {other}"),
        Ok(_) => panic!("a drifted index cannot be reused"),
    }

    let (index, outcome) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("a drifted index is ours to rebuild");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    assert_eq!(outcome.rebuilt, Some(RebuildReason::SchemaDrift));
    assert!(!index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("the repaired index answers")
        .is_empty());
    drop(index);

    // The repair is real: the column this build reads is back.
    let db = Connection::open(&path).expect("reopen the repaired index");
    let columns: Vec<String> = db
        .prepare("SELECT name FROM pragma_table_info('chunks') ORDER BY cid")
        .expect("read the schema")
        .query_map([], |row| row.get(0))
        .expect("read the schema")
        .collect::<Result<_, _>>()
        .expect("read the schema");
    assert_eq!(
        columns,
        vec![
            "id",
            "document_id",
            "title",
            "heading",
            "content",
            "full_doc",
            "spans",
            "characters",
            "source_id"
        ]
    );
}

/// A missing core table does not make this build's own index foreign.
///
/// The signature shape alone is not proof once a core table is gone, but
/// `rust_index_metadata.format_version` is: only this build writes that key.
/// A Rust-built index whose `index_statistics` was dropped is therefore drift,
/// and rebuilds without `--force`.
#[test]
fn a_missing_core_table_is_rebuilt_when_format_version_proves_it() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (built, _) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("build the index");
    drop(built);
    {
        let db = Connection::open(&path).expect("reopen the index");
        db.execute_batch("DROP TABLE index_statistics")
            .expect("drop a core table");
    }

    let (index, outcome) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("a file with this build's format_version is ours to rebuild");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    assert_eq!(outcome.rebuilt, Some(RebuildReason::SchemaDrift));
    assert!(!index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("the repaired index answers")
        .is_empty());
}

/// Drift in the provenance table itself: `metadata.signature` renamed.
///
/// `inspect` cannot read a column that is gone, so it reports the provenance as
/// unknown instead of propagating a bare SQL error, and the rebuild recreates
/// the table.  The decision table sees the missing signature first, which is
/// what it reports.
#[test]
fn a_drifted_metadata_column_rebuilds() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (built, _) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("build the index");
    drop(built);
    {
        let db = Connection::open(&path).expect("reopen the index");
        db.execute_batch("ALTER TABLE metadata RENAME COLUMN signature TO sig")
            .expect("drift the metadata schema");
    }

    let (index, outcome) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("a drifted provenance table is ours to rebuild");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    assert_eq!(
        outcome.rebuilt,
        Some(RebuildReason::SignatureChanged { field: "signature" })
    );
    assert!(!index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("the repaired index answers")
        .is_empty());
}

/// Under `Strict` the drift is reported instead of written: that policy never
/// replaces an index.
#[test]
fn a_drifted_index_is_reported_under_strict() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (built, _) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("build the index");
    drop(built);
    {
        let db = Connection::open(&path).expect("reopen the index");
        db.execute_batch("ALTER TABLE chunks RENAME COLUMN content TO body_text")
            .expect("drift the chunks schema");
    }
    let before = fs::read(&path).expect("the index bytes");

    match CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Strict),
    ) {
        Err(OpenError::SchemaDrift { tables }) => assert_eq!(tables, vec!["chunks".to_owned()]),
        Err(other) => panic!("unexpected error: {other}"),
        Ok((_, outcome)) => panic!("strict must not rewrite a drifted index: {outcome:?}"),
    }
    assert_eq!(
        fs::read(&path).expect("the index bytes after the refusal"),
        before,
        "a strict refusal must not touch the index"
    );
}

/// `--force` overrides only the foreign-database refusal; it does not disable
/// the drift verdict.  A drifted index under `Strict` still reports
/// `SchemaDrift` and keeps its bytes.
#[test]
fn force_does_not_disable_the_schema_drift_verdict() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (built, _) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("build the index");
    drop(built);
    {
        let db = Connection::open(&path).expect("reopen the index");
        db.execute_batch("ALTER TABLE chunks RENAME COLUMN content TO body_text")
            .expect("drift the chunks schema");
    }
    let before = fs::read(&path).expect("the index bytes");

    let force = IndexOptions {
        force: true,
        ..options(RebuildPolicy::Strict)
    };
    match CorpusIndex::open(&path, &documents(), "corpus-fingerprint", force) {
        Err(OpenError::SchemaDrift { tables }) => assert_eq!(tables, vec!["chunks".to_owned()]),
        Err(other) => panic!("unexpected error: {other}"),
        Ok((_, outcome)) => panic!("strict must not rewrite a drifted index: {outcome:?}"),
    }
    assert_eq!(
        fs::read(&path).expect("the index bytes after the refusal"),
        before,
        "a strict refusal must not touch the index"
    );
}

/// `Always` rebuilds every index for its own reason.
///
/// The drift verdict is consulted only when the decision table chose `Reuse`,
/// so `Always` reports the policy's reason (`CompiledIn`), never
/// `SchemaDrift` — the documented `Always` outcome.
#[test]
fn always_rebuilds_a_drifted_index_with_its_own_reason() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (built, _) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("build the index");
    drop(built);
    {
        let db = Connection::open(&path).expect("reopen the index");
        db.execute_batch("ALTER TABLE chunks RENAME COLUMN content TO body_text")
            .expect("drift the chunks schema");
    }

    let (index, outcome) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("always rebuilds a drifted index");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    assert_eq!(outcome.rebuilt, Some(RebuildReason::CompiledIn));
    assert!(!index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("the rebuilt index answers")
        .is_empty());
}

/// A file with the four core tables' exact shape but a signature that is not a
/// signature is not this build's index.
///
/// The table shape alone is a coincidence a user database can produce (SQLite
/// lets a table be called `metadata`), so the provenance has to carry the proof:
/// here the signature is junk and there is no `rust_index_metadata`, and the file
/// is refused with its bytes intact.
#[test]
fn a_sag2_shaped_file_with_a_malformed_signature_is_refused() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (built, _) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    )
    .expect("build the index");
    drop(built);
    {
        let db = Connection::open(&path).expect("reopen the index");
        db.execute_batch(
            "DROP TABLE rust_index_metadata;
             UPDATE metadata SET signature='my own signature';",
        )
        .expect("remove the provenance");
    }
    let before = fs::read(&path).expect("the file bytes");

    match CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::Always),
    ) {
        Err(OpenError::NotAnIndex { tables }) => assert_eq!(tables, vec!["metadata".to_owned()]),
        Err(other) => panic!("unexpected error: {other}"),
        Ok((_, outcome)) => panic!("a malformed signature must be refused, got {outcome:?}"),
    }
    assert_eq!(
        fs::read(&path).expect("the file bytes after the refusal"),
        before,
        "a refused build must not touch the file"
    );
}

/// A file with no tables at all is an empty database, not someone else's data:
/// the README promises it is accepted, and the build may use it.
#[test]
fn an_empty_database_is_accepted() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("empty.sqlite");
    drop(Connection::open(&path).expect("create an empty database"));
    assert!(fs::metadata(&path).expect("the empty file").len() < 4096);

    let (index, outcome) = CorpusIndex::open(
        &path,
        &documents(),
        "corpus-fingerprint",
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("an empty database is not a foreign database");
    assert_eq!(outcome.action, OpenAction::Built);
    assert!(!index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("the new index answers")
        .is_empty());
}
