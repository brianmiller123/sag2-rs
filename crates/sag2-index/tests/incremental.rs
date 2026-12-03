//! The opt-in incremental (per-document) update mode (S3-4,
//! `reviews/2026-12-03-sagwiki-vs-sag2rs/slice-3-index-lifecycle.md`).
//!
//! The fixture builds a contentless index with `contentless_delete=1`,
//! mutates the source tree, applies [`update_from_directory`] and compares the
//! result with a full rebuild of the final corpus: ids are not comparable, so
//! results are compared by path, span and score, and the cached statistics by
//! their values.  The default schema is pinned separately — an update may not
//! change what a plain build writes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sag2_index::{
    open_recorded, register_rank, update_from_directory, BuildError, CorpusIndex, Document,
    DocumentIdx, IndexOptions, OpenAction, QueryOptions, RebuildPolicy, SAG_STATS_SQL,
};

/// One corpus file: a name (also its title, which the directory walk takes
/// from the file stem) and its contents.
type Source<'a> = (&'a str, &'a str);

/// The 3-document fixture the incremental test starts from.
const INITIAL: [Source<'_>; 3] = [
    ("alpha", "alpha shared orchard\n"),
    ("bravo", "bravo shared meadow\n"),
    ("charlie", "charlie shared river\n"),
];

/// The same tree after modifying `bravo`, deleting `charlie` and adding
/// `delta`.
const FINAL: [Source<'_>; 3] = [
    ("alpha", "alpha shared orchard\n"),
    ("bravo", "bravo shared meadow lantern\n"),
    ("delta", "delta shared lantern\n"),
];

/// One built fixture: the index, its source tree and the temp directory that
/// owns both.
struct Fixture {
    _directory: tempfile::TempDir,
    tree: PathBuf,
    index: PathBuf,
}

fn write_tree(tree: &Path, files: &[Source<'_>]) {
    for (name, contents) in files {
        let path = tree.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("source directory");
        }
        fs::write(path, contents).expect("source file");
    }
}

/// The corpus rows a directory build takes: title = file stem (here the name),
/// `path` = relative path, text unused because `source_dir` reads the tree.
fn rows<'a>(files: &'a [Source<'a>]) -> Vec<Document<'a>> {
    files
        .iter()
        .map(|&(name, _)| Document {
            title: name,
            text: "",
            path: Some(name),
            idx: DocumentIdx::Absent,
        })
        .collect()
}

fn options(tree: &Path, incremental: bool) -> IndexOptions {
    IndexOptions {
        source_dir: Some(tree.to_owned()),
        incremental,
        rebuild: RebuildPolicy::Always,
        ..IndexOptions::default()
    }
}

/// Build the initial incremental index (fingerprint `"fixture"`, which the
/// update may replace with the tree fingerprint).
fn fixture(files: &[Source<'_>]) -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir(&tree).expect("source dir");
    write_tree(&tree, files);
    let index = directory.path().join("index.sqlite");
    let documents = rows(files);
    CorpusIndex::open(&index, &documents, "fixture", options(&tree, true))
        .expect("build the incremental fixture");
    Fixture {
        _directory: directory,
        tree,
        index,
    }
}

/// Open `index` for reading against its tree.
fn open(index: &Path, tree: &Path) -> CorpusIndex {
    open_recorded(
        index,
        None,
        QueryOptions {
            source_dir: Some(tree.to_owned()),
            ..QueryOptions::default()
        },
    )
    .expect("open the index")
}

/// Build a full index of `files` at `index` with `fingerprint`, using the
/// default (non-incremental) schema, and return it open for reading.
fn rebuild(index: &Path, tree: &Path, files: &[Source<'_>], fingerprint: &str) -> CorpusIndex {
    let documents = rows(files);
    CorpusIndex::open(index, &documents, fingerprint, options(tree, false))
        .expect("rebuild the final corpus")
        .0
}

/// One hit reduced to what two corpora with different ids can share: the
/// source path, the chunk spans and the BM25 score.
type ComparableHit = (String, Vec<(u64, u64)>, f64);

/// `(path, spans, score)` of every hit for `term`, ordered so two corpora whose
/// ids differ still compare equal.
fn hits(index: &CorpusIndex, term: &str) -> Vec<ComparableHit> {
    let expression = index.match_query(term).expect("expression");
    let mut hits: Vec<ComparableHit> = index
        .retrieve(&expression, &BTreeSet::new(), 32, None)
        .expect("retrieve")
        .into_iter()
        .map(|hit| {
            let (path, _) = index
                .source_identity(hit.document_id)
                .expect("source identity")
                .expect("a contentless index has a path map");
            (path, hit.spans, hit.score)
        })
        .collect();
    hits.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.total_cmp(&right.2))
    });
    hits
}

/// The stored `path -> document_id` map, in path order.
fn source_files(index: &Path) -> BTreeMap<String, i64> {
    let db = Connection::open(index).expect("open the index");
    let rows: Vec<(String, i64)> = db
        .prepare("SELECT path, document_id FROM source_files ORDER BY path")
        .expect("statement")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("rows")
        .collect::<Result<_, _>>()
        .expect("values");
    rows.into_iter().collect()
}

/// The `-avgdl` BM25 statistics blob's first field for `term`.
///
/// `sag_stats` computes it from the live FTS index (row count and total token
/// size), so a partial update that leaves the wrong rows behind shows up here
/// even when the cached `index_statistics` row is right.
fn avgdl(index: &Path, term: &str) -> f64 {
    let db = Connection::open(index).expect("open the index");
    register_rank(&db).expect("the rank extension registers");
    let blob: Vec<u8> = db
        .query_row(SAG_STATS_SQL, [term], |row| row.get(0))
        .expect("sag_stats");
    f64::from_le_bytes(blob[..8].try_into().expect("one f64"))
}

/// The `chunk_fts` DDL `sqlite_master` records.
fn fts_sql(index: &Path) -> String {
    Connection::open(index)
        .expect("open the index")
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='chunk_fts'",
            [],
            |row| row.get(0),
        )
        .expect("the FTS table")
}

/// SQLite's own FTS5 integrity check: it recomputes the row count and every
/// column's token total from the index and compares them with the persisted
/// averages record the update repairs.
fn fts_integrity_check(index: &Path) {
    Connection::open(index)
        .expect("open the index")
        .execute_batch("INSERT INTO chunk_fts(chunk_fts) VALUES('integrity-check')")
        .expect("SQLite's FTS5 integrity check passes");
}

#[test]
fn an_update_matches_a_full_rebuild_by_path_span_and_score() {
    let fixture = fixture(&INITIAL);
    let before = source_files(&fixture.index);
    let old_max = before.values().copied().max().expect("three documents");

    // Modify one, delete one, add one.
    write_tree(&fixture.tree, &[FINAL[0], FINAL[1]]);
    fs::remove_file(fixture.tree.join("charlie")).expect("delete charlie");
    fs::write(fixture.tree.join("delta"), FINAL[2].1).expect("add delta");

    let report = update_from_directory(
        &fixture.index,
        &fixture.tree,
        None,
        &options(&fixture.tree, true),
        &sag2_index::RUNTIME_VERSIONS,
        None,
    )
    .expect("update");
    assert_eq!(report.added, 1, "delta is new");
    assert_eq!(report.updated, 1, "bravo changed");
    assert_eq!(report.removed, 1, "charlie vanished");
    assert_eq!(report.unchanged, 1, "alpha is untouched");
    assert_eq!(report.documents, 3);

    let after = source_files(&fixture.index);
    assert!(!after.contains_key("charlie"), "deleted path is absent");
    assert_eq!(
        after.get("alpha"),
        before.get("alpha"),
        "an unchanged document keeps its id"
    );
    assert_eq!(
        after.get("bravo"),
        before.get("bravo"),
        "a replaced document keeps its id"
    );
    let delta = after["delta"];
    assert!(
        delta > old_max,
        "an added document is allocated above the previous maximum ({delta} <= {old_max})"
    );
    assert_eq!(report.fingerprint.len(), 64, "a tree fingerprint is sha256");

    // A full rebuild of the same final corpus: same chunk set, same
    // statistics.  Its ids are the sequential positions, which is exactly why
    // the comparison below goes through the path map.
    let rebuilt_path = fixture._directory.path().join("rebuilt.sqlite");
    let rebuilt = rebuild(&rebuilt_path, &fixture.tree, &FINAL, &report.fingerprint);
    let updated = open(&fixture.index, &fixture.tree);

    for term in ["shared", "lantern", "orchard", "meadow", "river", "delta"] {
        assert_eq!(
            hits(&updated, term),
            hits(&rebuilt, term),
            "results for {term:?} must match a full rebuild"
        );
    }
    let expected = rebuilt.statistics();
    let actual = &report.statistics;
    assert_eq!(actual.total, expected.total, "N");
    assert_eq!(actual.document_count, expected.document_count);
    assert_eq!(actual.frequencies, expected.frequencies, "df");
    assert_eq!(actual.title_phrases, expected.title_phrases);
    assert_eq!(actual.aliases, expected.aliases);
    assert_eq!(actual.diversity_idf, expected.diversity_idf);
    assert!(actual.source_statistics_complete);
    assert_eq!(
        avgdl(&fixture.index, "shared"),
        avgdl(&rebuilt_path, "shared"),
        "avgdl"
    );
    fts_integrity_check(&fixture.index);
    fts_integrity_check(&rebuilt_path);

    // The stored signature is the one the same corpus produces, so an open
    // reuses the artifact instead of rebuilding it.
    let documents = rows(&FINAL);
    let (reused, outcome) = CorpusIndex::open(
        &fixture.index,
        &documents,
        &report.fingerprint,
        IndexOptions {
            rebuild: RebuildPolicy::OnCorpusChange,
            ..options(&fixture.tree, true)
        },
    )
    .expect("open the updated index");
    assert_eq!(outcome.action, OpenAction::Reused);
    assert_eq!(outcome.rebuilt, None);
    assert_eq!(reused.statistics(), expected);
    drop(updated);
}

#[test]
fn an_unchanged_tree_touches_nothing() {
    let fixture = fixture(&INITIAL);
    let before = fs::read(&fixture.index).expect("the artifact bytes");
    // A handle opened before the update: a no-op update moves neither the epoch
    // nor the identity, so the guard does not fire.
    let live = open(&fixture.index, &fixture.tree);
    let base = options(&fixture.tree, true);
    // The fixture's caller-chosen fingerprint is preserved by an update that
    // names it; with no changed file and the same signature the file is not
    // written at all.
    let report = update_from_directory(
        &fixture.index,
        &fixture.tree,
        Some("fixture"),
        &base,
        &sag2_index::RUNTIME_VERSIONS,
        None,
    )
    .expect("no-op update");
    assert_eq!(
        (
            report.added,
            report.updated,
            report.removed,
            report.unchanged
        ),
        (0, 0, 0, 3)
    );
    assert_eq!(
        fs::read(&fixture.index).expect("the artifact bytes after the no-op"),
        before,
        "a no-op update must not write the index"
    );
    assert_eq!(
        hits(&live, "shared").len(),
        3,
        "a live handle keeps answering after a no-op update"
    );
}

#[test]
fn a_failed_update_leaves_the_previous_index_unchanged_and_searchable() {
    let fixture = fixture(&INITIAL);
    let before = fs::read(&fixture.index).expect("the artifact bytes");
    write_tree(&fixture.tree, &[FINAL[0], FINAL[1]]);
    fs::remove_file(fixture.tree.join("charlie")).expect("delete charlie");
    fs::write(fixture.tree.join("delta"), FINAL[2].1).expect("add delta");
    // A file the walk cannot decode: the update fails before the write
    // transaction.
    fs::write(fixture.tree.join("broken"), [0xff_u8, 0xfe, 0x00]).expect("broken file");

    let error = update_from_directory(
        &fixture.index,
        &fixture.tree,
        None,
        &options(&fixture.tree, true),
        &sag2_index::RUNTIME_VERSIONS,
        None,
    )
    .expect_err("a non-UTF-8 file fails the update");
    assert!(
        matches!(error, BuildError::NotUtf8 { .. }),
        "expected NotUtf8, got {error}"
    );
    assert_eq!(
        fs::read(&fixture.index).expect("the artifact bytes after the failure"),
        before,
        "a failed update must leave the artifact byte-identical"
    );
    fs::remove_file(fixture.tree.join("broken")).expect("remove the broken file");
    // Restore the tree the old index was built against: the artifact is intact,
    // and its rows cite the original files.
    write_tree(&fixture.tree, &INITIAL);
    fs::remove_file(fixture.tree.join("delta")).expect("remove delta");
    let index = open(&fixture.index, &fixture.tree);
    assert_eq!(hits(&index, "river").len(), 1, "the old corpus still reads");
    assert_eq!(hits(&index, "delta").len(), 0);
}

#[test]
fn a_write_failure_rolls_back_every_statement() {
    let fixture = fixture(&INITIAL);
    // Abort after the FTS and `chunks` deletes: the failure lands mid
    // transaction, so the rollback has to restore those two tables as well as
    // stopping the `source_files` delete.
    Connection::open(&fixture.index)
        .expect("open the index")
        .execute_batch(
            "CREATE TRIGGER block_source_delete BEFORE DELETE ON source_files \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .expect("install the failing trigger");
    let before = fs::read(&fixture.index).expect("the artifact bytes");
    fs::remove_file(fixture.tree.join("charlie")).expect("delete charlie");
    fs::write(fixture.tree.join("delta"), FINAL[2].1).expect("add delta");

    let error = update_from_directory(
        &fixture.index,
        &fixture.tree,
        None,
        &options(&fixture.tree, true),
        &sag2_index::RUNTIME_VERSIONS,
        None,
    )
    .expect_err("the trigger fails the transaction");
    assert!(
        matches!(error, BuildError::Sqlite(_)),
        "expected Sqlite, got {error}"
    );
    assert_eq!(
        fs::read(&fixture.index).expect("the artifact bytes after the rollback"),
        before,
        "the rolled-back artifact must be byte-identical"
    );

    Connection::open(&fixture.index)
        .expect("open the index")
        .execute_batch("DROP TRIGGER block_source_delete")
        .expect("remove the trigger");
    // The tree was mutated for the update; put back the files the rolled-back
    // index cites before searching it.
    write_tree(&fixture.tree, &INITIAL);
    fs::remove_file(fixture.tree.join("delta")).expect("remove delta");
    let index = open(&fixture.index, &fixture.tree);
    // `charlie` was never deleted: its chunks came back with the rollback.
    assert_eq!(hits(&index, "river").len(), 1);
    assert_eq!(hits(&index, "delta").len(), 0);
}

#[test]
fn a_default_build_is_not_incremental_and_is_refused() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir(&tree).expect("source dir");
    write_tree(&tree, &INITIAL);
    let index = directory.path().join("default.sqlite");
    let documents = rows(&INITIAL);
    CorpusIndex::open(&index, &documents, "fixture", options(&tree, false)).expect("default build");

    assert_eq!(
        fts_sql(&index),
        "CREATE VIRTUAL TABLE chunk_fts USING fts5(title,heading,body,content='')",
        "the default contentless schema stays byte-for-byte what it was"
    );
    let before = fs::read(&index).expect("the artifact bytes");
    let error = update_from_directory(
        &index,
        &tree,
        None,
        &options(&tree, true),
        &sag2_index::RUNTIME_VERSIONS,
        None,
    )
    .expect_err("a default build cannot be updated in place");
    assert!(
        matches!(error, BuildError::NotIncremental),
        "expected NotIncremental, got {error}"
    );
    assert_eq!(
        fs::read(&index).expect("the artifact bytes after the refusal"),
        before
    );

    // A materialised build cannot take the incremental layout either.
    let materialised = directory.path().join("materialised.sqlite");
    let materialised_documents = rows(&INITIAL);
    let error = CorpusIndex::open(
        &materialised,
        &materialised_documents,
        "fixture",
        IndexOptions {
            incremental: true,
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect_err("the incremental schema needs a source_dir");
    assert!(
        matches!(
            error,
            sag2_index::OpenError::Build(BuildError::IncrementalNeedsSourceDir)
        ),
        "expected IncrementalNeedsSourceDir, got {error}"
    );
}

#[test]
fn an_incremental_build_differs_from_the_default_only_in_the_fts_ddl() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir(&tree).expect("source dir");
    write_tree(&tree, &INITIAL);
    let default = directory.path().join("default.sqlite");
    let incremental = directory.path().join("incremental.sqlite");
    let documents = rows(&INITIAL);
    CorpusIndex::open(&default, &documents, "fixture", options(&tree, false))
        .expect("default build");
    let documents = rows(&INITIAL);
    CorpusIndex::open(&incremental, &documents, "fixture", options(&tree, true))
        .expect("incremental build");

    assert_eq!(
        fts_sql(&incremental),
        "CREATE VIRTUAL TABLE chunk_fts USING fts5(title,heading,body,content='',\
         contentless_delete=1)",
        "the opt-in DDL is the only schema difference"
    );
    assert!(!fts_sql(&default).contains("contentless_delete"));
    assert_eq!(
        hits(&open(&default, &tree), "shared"),
        hits(&open(&incremental, &tree), "shared"),
        "the two layouts answer the same corpus identically"
    );
}

#[test]
fn a_duplicate_transition_matches_a_full_rebuild() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir(&tree).expect("source dir");
    // Two paths whose *stem* and contents are identical: the build dedups by
    // `title + "\n" + text`, so only the first path is indexed.
    let duplicated: [Source<'_>; 2] = [
        ("one/dup", "twin shared text\n"),
        ("two/dup", "twin shared text\n"),
    ];
    write_tree(&tree, &duplicated);
    let index = directory.path().join("index.sqlite");
    let documents = vec![
        Document {
            title: "dup",
            text: "",
            path: Some("one/dup"),
            idx: DocumentIdx::Absent,
        },
        Document {
            title: "dup",
            text: "",
            path: Some("two/dup"),
            idx: DocumentIdx::Absent,
        },
    ];
    CorpusIndex::open(&index, &documents, "fixture", options(&tree, true)).expect("build");
    assert_eq!(
        source_files(&index).keys().cloned().collect::<Vec<_>>(),
        vec!["one/dup".to_owned()]
    );

    // Removing the indexed copy makes the previously skipped one the keeper.
    fs::remove_file(tree.join("one/dup")).expect("delete one/dup");
    let report = update_from_directory(
        &index,
        &tree,
        None,
        &options(&tree, true),
        &sag2_index::RUNTIME_VERSIONS,
        None,
    )
    .expect("update");
    assert_eq!((report.added, report.removed), (1, 1));
    assert_eq!(
        source_files(&index).keys().cloned().collect::<Vec<_>>(),
        vec!["two/dup".to_owned()]
    );

    let rebuilt_path = directory.path().join("rebuilt.sqlite");
    let final_documents = vec![Document {
        title: "dup",
        text: "",
        path: Some("two/dup"),
        idx: DocumentIdx::Absent,
    }];
    let rebuilt = CorpusIndex::open(
        &rebuilt_path,
        &final_documents,
        &report.fingerprint,
        options(&tree, false),
    )
    .expect("rebuild")
    .0;
    let updated = open(&index, &tree);
    for term in ["twin", "shared"] {
        assert_eq!(hits(&updated, term), hits(&rebuilt, term));
    }
    assert_eq!(report.statistics, rebuilt.statistics().clone());
}

#[test]
fn analysis_options_must_match_the_index() {
    let fixture = fixture(&INITIAL);
    let before = fs::read(&fixture.index).expect("the artifact bytes");
    let mut mismatch = options(&fixture.tree, true);
    mismatch.chunk_chars = IndexOptions::default().chunk_chars + 100;
    let error = update_from_directory(
        &fixture.index,
        &fixture.tree,
        None,
        &mismatch,
        &sag2_index::RUNTIME_VERSIONS,
        None,
    )
    .expect_err("another chunk target is a different analysis contract");
    match error {
        BuildError::SignatureMismatch { field, .. } => assert_eq!(field, "chunk_chars"),
        other => panic!("expected SignatureMismatch, got {other}"),
    }
    assert_eq!(
        fs::read(&fixture.index).expect("the artifact bytes after the refusal"),
        before
    );
}
