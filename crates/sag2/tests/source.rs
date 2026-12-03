//! `B20` (`S7-4`): the `Source` citation type over a contentless index.
//!
//! Every test builds its own index from a temp source tree; nothing outside the
//! temporary directory is read.

use std::fs;
use std::path::{Path, PathBuf};

use sag2::{
    open_recorded, CorpusIndex, Document, DocumentIdx, IndexOptions, QueryError, QueryOptions,
    RebuildPolicy, Source, SourceError,
};
use sha2::{Digest, Sha256};

/// Non-ASCII on purpose: the offsets are code points, not bytes.
const TEXT: &str = "Alpha βήτα gamma δέλτα epsilon ζήτα.\n";

struct Fixture {
    _directory: tempfile::TempDir,
    tree: PathBuf,
    index: PathBuf,
}

impl Fixture {
    fn new(text: &str) -> Self {
        let directory = tempfile::tempdir().expect("temp dir");
        let tree = directory.path().join("sources");
        fs::create_dir_all(&tree).expect("source tree");
        fs::write(tree.join("doc.md"), text).expect("source file");
        let index = directory.path().join("index.sqlite");
        build(&tree, &index);
        Fixture {
            _directory: directory,
            tree,
            index,
        }
    }

    fn open(&self) -> CorpusIndex {
        open_recorded(
            &self.index,
            None,
            QueryOptions {
                source_dir: Some(self.tree.clone()),
                ..QueryOptions::default()
            },
        )
        .expect("reopen the contentless index")
    }
}

/// Build a one-document contentless index reading `tree/doc.md`.
fn build(tree: &Path, index: &Path) -> CorpusIndex {
    CorpusIndex::open(
        index,
        &[Document {
            title: "doc",
            text: "",
            path: Some("doc.md"),
            idx: DocumentIdx::Absent,
        }],
        "source-fixture",
        IndexOptions {
            source_dir: Some(tree.to_path_buf()),
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the fixture index")
    .0
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn a_source_content_round_trips_in_code_points() {
    let fixture = Fixture::new(TEXT);
    let index = fixture.open();
    let characters: Vec<char> = TEXT.chars().collect();
    let expected: String = characters[6..13].iter().collect();

    let source = Source::read(&index, 1, 6, 13).expect("the passage is readable");
    assert_eq!(source.content, expected);
    assert_eq!(source.path, "doc.md");
    assert_eq!(source.version, sha256_hex(TEXT.as_bytes()));
    assert_eq!((source.start_char, source.end_char), (6, 13));

    let whole = Source::read(&index, 1, 0, characters.len()).expect("the whole file is readable");
    assert_eq!(whole.content, TEXT);
}

#[test]
fn a_source_id_is_stable_for_the_same_passage() {
    let fixture = Fixture::new(TEXT);
    let index = fixture.open();
    let first = Source::read(&index, 1, 2, 8).expect("the passage is readable");
    let again = Source::read(&index, 1, 2, 8).expect("the passage is readable again");
    assert_eq!(first.source_id, again.source_id);

    // A different index file over the same tree shares the id: the identity is
    // path + version + range, not the index handle.
    drop(index);
    let second_index = fixture._directory.path().join("second.sqlite");
    let rebuilt = build(&fixture.tree, &second_index);
    let other = Source::read(&rebuilt, 1, 2, 8).expect("the rebuilt index reads");
    assert_eq!(first.version, other.version);
    assert_eq!(first.source_id, other.source_id);

    // A different range is a different citation.
    let elsewhere = Source::read(&rebuilt, 1, 2, 9).expect("the wider range is readable");
    assert_ne!(first.source_id, elsewhere.source_id);
}

#[test]
fn a_version_change_yields_a_new_source_id() {
    let fixture = Fixture::new(TEXT);
    let index = fixture.open();
    let before = Source::read(&index, 1, 0, 5).expect("the passage is readable");
    drop(index);

    fs::write(fixture.tree.join("doc.md"), "Bravo καινούργιο κείμενο.\n").expect("edit the file");
    let rebuilt = build(&fixture.tree, &fixture.index);
    let after = Source::read(&rebuilt, 1, 0, 5).expect("the new passage is readable");

    assert_ne!(before.version, after.version, "the digest moved");
    assert_ne!(before.source_id, after.source_id);
}

#[test]
fn a_changed_or_missing_source_file_surfaces_the_typed_error() {
    let fixture = Fixture::new(TEXT);
    let index = fixture.open();

    fs::write(
        fixture.tree.join("doc.md"),
        "changed underneath the index\n",
    )
    .expect("edit");
    match Source::read(&index, 1, 0, 1) {
        Err(SourceError::Read(QueryError::SourceChanged { path })) => {
            assert!(path.ends_with("doc.md"), "{}", path.display());
        }
        other => panic!("expected SourceChanged, got {other:?}"),
    }

    fs::remove_file(fixture.tree.join("doc.md")).expect("remove");
    match Source::read(&index, 1, 0, 1) {
        Err(SourceError::Read(QueryError::SourceIo { path, .. })) => {
            assert!(path.ends_with("doc.md"), "{}", path.display());
        }
        other => panic!("expected SourceIo, got {other:?}"),
    }
}

#[test]
fn a_range_outside_the_source_is_refused() {
    let fixture = Fixture::new(TEXT);
    let index = fixture.open();
    let characters = TEXT.chars().count();

    match Source::read(&index, 1, 9, 3) {
        Err(SourceError::Range {
            start_char: 9,
            end_char: 3,
            characters: length,
        }) => assert_eq!(length, characters),
        other => panic!("expected an inverted-range refusal, got {other:?}"),
    }
    match Source::read(&index, 1, 0, characters + 1) {
        Err(SourceError::Range { end_char, .. }) => assert_eq!(end_char, characters + 1),
        other => panic!("expected a past-the-end refusal, got {other:?}"),
    }
}

#[test]
fn a_materialised_index_has_no_source_to_cite() {
    let directory = tempfile::tempdir().expect("temp dir");
    let index_path = directory.path().join("materialised.sqlite");
    let index = CorpusIndex::open(
        &index_path,
        &[Document {
            title: "doc",
            text: "hello world",
            path: Some("doc.md"),
            idx: DocumentIdx::Absent,
        }],
        "source-fixture",
        IndexOptions {
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the materialised fixture")
    .0;

    match Source::read(&index, 1, 0, 1) {
        Err(SourceError::Read(QueryError::SourceMissing { document_id: 1 })) => {}
        other => panic!("expected SourceMissing, got {other:?}"),
    }
}
