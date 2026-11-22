//! The `source_dir` (contentless) read path: layout detection, source
//! materialisation and its error semantics (`sag2.py:533-558`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sag2_index::{
    open_recorded, CorpusIndex, Document, DocumentIdx, IndexOptions, OpenError, Profile,
    QueryError, QueryOptions, RebuildPolicy,
};
use sha2::{Digest, Sha256};

/// One built fixture: the index file and the source tree it was built against.
struct Fixture {
    _directory: tempfile::TempDir,
    index: PathBuf,
    tree: PathBuf,
}

/// Build a contentless index over `files` (`name`, `contents`).
fn fixture(files: &[(&str, &str)]) -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    for (name, contents) in files {
        let path = tree.join(name);
        fs::create_dir_all(path.parent().expect("a parent")).expect("source dir");
        fs::write(&path, contents).expect("source file");
    }
    let index = directory.path().join("index.sqlite");
    let documents: Vec<Document<'_>> = files
        .iter()
        .map(|(name, _)| Document {
            title: name,
            // A contentless build reads the text from `path`; this is unused.
            text: "",
            path: Some(name),
            idx: DocumentIdx::Absent,
        })
        .collect();
    CorpusIndex::open(
        &index,
        &documents,
        "source-fixture",
        IndexOptions {
            source_dir: Some(tree.clone()),
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the contentless fixture");
    Fixture {
        _directory: directory,
        index,
        tree,
    }
}

/// Open `index` for reading, optionally with a source tree.
fn open(index: &Path, tree: Option<&Path>) -> Result<CorpusIndex, OpenError> {
    open_recorded(
        index,
        None,
        QueryOptions {
            source_dir: tree.map(Path::to_path_buf),
            ..QueryOptions::default()
        },
    )
}

/// Retrieve with `term` and return the hits.
fn retrieve(index: &CorpusIndex, term: &str) -> Result<Vec<sag2_index::Hit>, QueryError> {
    let expression = index.match_query(term).expect("expression");
    index.retrieve(&expression, &BTreeSet::new(), 10, None)
}

/// Rewrite the fixture's single chunk row's `spans` and `source_files` digest.
fn rewrite(index: &Path, sql: &str, params: &[&dyn rusqlite::ToSql]) {
    let db = Connection::open(index).expect("write the fixture");
    db.execute(sql, params).expect("update the fixture");
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn a_contentless_index_without_a_source_dir_is_refused() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let error = open(&fixture.index, None).expect_err("a contentless open needs the tree");
    assert!(
        matches!(error, OpenError::SourceDirRequired),
        "expected SourceDirRequired, got {error}"
    );
}

#[test]
fn a_contentless_read_materialises_the_row_body_and_has_no_full_doc() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let hits = retrieve(&index, "alpha").expect("retrieve");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].content, "Alpha beta.");
    assert_eq!(hits[0].full_doc, None);
    assert_eq!(hits[0].spans, vec![(0, 11)]);
    assert_eq!(hits[0].characters, 11);
}

#[test]
fn a_changed_source_is_a_source_changed_error() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    fs::write(fixture.tree.join("alpha.txt"), "Alpha beta!").expect("mutate");
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let error = retrieve(&index, "alpha").expect_err("a changed source must be refused");
    match error {
        QueryError::SourceChanged { path } => {
            assert!(path.ends_with("alpha.txt"), "got {}", path.display());
        }
        other => panic!("expected SourceChanged, got {other}"),
    }
}

#[test]
fn a_deleted_source_is_a_source_io_error() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    fs::remove_file(fixture.tree.join("alpha.txt")).expect("delete");
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let error = retrieve(&index, "alpha").expect_err("a deleted source must be refused");
    match error {
        QueryError::SourceIo { path, error } => {
            assert!(path.ends_with("alpha.txt"), "got {}", path.display());
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("expected SourceIo, got {other}"),
    }
}

#[test]
fn a_non_utf8_source_with_a_matching_digest_is_refused() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let bytes = [0xff_u8, 0xfe, b'a', b'b', b'c'];
    fs::write(fixture.tree.join("alpha.txt"), bytes).expect("mutate");
    rewrite(
        &fixture.index,
        "UPDATE source_files SET sha256 = ?1 WHERE document_id = 1",
        &[&sha256_hex(&bytes)],
    );
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let error = retrieve(&index, "alpha").expect_err("non-UTF-8 must be refused, not lossy");
    match error {
        QueryError::SourceNotUtf8 { path } => {
            assert!(path.ends_with("alpha.txt"), "got {}", path.display());
        }
        other => panic!("expected SourceNotUtf8, got {other}"),
    }
}

#[test]
fn an_absolute_source_path_overrides_the_tree() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let elsewhere = fixture._directory.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).expect("dir");
    let absolute = elsewhere.join("absolute.txt");
    fs::write(&absolute, "Absolute gamma delta.").expect("write");
    let documents = [Document {
        title: "Absolute",
        text: "",
        path: Some(absolute.to_str().expect("utf-8 path")),
        idx: DocumentIdx::Absent,
    }];
    CorpusIndex::open(
        &fixture.index,
        &documents,
        "absolute-fixture",
        IndexOptions {
            source_dir: Some(fixture.tree.clone()),
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build with an absolute row path");
    // A *wrong* tree proves the absolute `source_files.path` wins, exactly as
    // Python's `Path.__truediv__` does (`sag2.py:543`).
    let wrong = fixture._directory.path().join("wrong");
    fs::create_dir_all(&wrong).expect("dir");
    let index = open(&fixture.index, Some(&wrong)).expect("open");
    let hits = retrieve(&index, "absolute").expect("retrieve");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].content, "Absolute gamma delta.");
}

#[test]
fn empty_spans_materialise_empty_content_not_a_panic() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    rewrite(&fixture.index, "UPDATE chunks SET spans = '[]'", &[]);
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let hits = retrieve(&index, "alpha").expect("retrieve");
    assert_eq!(hits[0].content, "");
}

#[test]
fn several_spans_join_with_two_newlines() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    rewrite(
        &fixture.index,
        "UPDATE chunks SET spans = '[[0,5],[6,11]]'",
        &[],
    );
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let hits = retrieve(&index, "alpha").expect("retrieve");
    // `source_content` joins non-newline-adjacent spans with two newlines
    // (`chunking.py:53-60`), never by slicing `start_char..end_char`.
    assert_eq!(hits[0].content, "Alpha\n\nbeta.");
}

#[test]
fn spans_outside_the_source_are_refused() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    rewrite(&fixture.index, "UPDATE chunks SET spans = '[[0,12]]'", &[]);
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let error = retrieve(&index, "alpha").expect_err("out-of-range spans must be refused");
    match error {
        QueryError::SourceSpans {
            id,
            start,
            end,
            characters,
        } => {
            assert_eq!((id, start, end, characters), (1, 0, 12, 11));
        }
        other => panic!("expected SourceSpans, got {other}"),
    }
}

#[test]
fn a_missing_source_files_row_is_refused() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    rewrite(&fixture.index, "DELETE FROM source_files", &[]);
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let error = retrieve(&index, "alpha").expect_err("a missing provenance row must be refused");
    assert!(
        matches!(error, QueryError::SourceMissing { document_id: 1 }),
        "got {error}"
    );
}

#[test]
fn a_materialised_index_ignores_a_source_dir() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index_path = directory.path().join("index.sqlite");
    let documents = [
        Document {
            title: "Anchor",
            text: "the anchor document",
            path: None,
            idx: DocumentIdx::Absent,
        },
        Document {
            title: "Birthplace",
            text: "a birthplace of things",
            path: None,
            idx: DocumentIdx::Absent,
        },
    ];
    CorpusIndex::open(
        &index_path,
        &documents,
        "materialised",
        IndexOptions {
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the materialised fixture");
    let wrong = directory.path().join("not-a-source-tree");
    let plain = open(&index_path, None).expect("open without a tree");
    let with_tree = open(&index_path, Some(&wrong)).expect("a wrong tree is ignored");
    let expression = plain.match_query("anchor").expect("expression");
    let expected = plain
        .retrieve(&expression, &BTreeSet::new(), 10, None)
        .expect("retrieve");
    let actual = with_tree
        .retrieve(&expression, &BTreeSet::new(), 10, None)
        .expect("retrieve");
    assert_eq!(actual.len(), 1);
    assert_eq!(actual, expected);
    assert!(
        actual[0].full_doc.is_some(),
        "a materialised row carries its body"
    );
}

#[test]
fn the_recorded_profile_is_unchanged_by_the_layout() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let existing = sag2_index::inspect(&fixture.index).expect("inspect");
    assert_eq!(
        sag2_index::recorded_profile(&existing).expect("profile"),
        Profile::Sag2ZhV1
    );
}
