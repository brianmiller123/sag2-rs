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

/// Point the fixture's single document at `relative`, recording the digest of
/// `served` — the text a reader that followed the row would materialise — and
/// return the error `retrieve` reports with the tree it resolved.
fn refusal_at(fixture: &Fixture, relative: &str, served: &str) -> (QueryError, PathBuf) {
    rewrite(
        &fixture.index,
        "UPDATE source_files SET path = ?1, sha256 = ?2 WHERE document_id = 1",
        &[&relative, &sha256_hex(served.as_bytes())],
    );
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let root = index
        .source_dir()
        .expect("a contentless handle has a tree")
        .to_path_buf();
    let error = retrieve(&index, "alpha").expect_err("the row's source must not be served");
    (error, root)
}

/// Whether `error` is the refusal of `root / relative`, the location the row
/// names.
fn is_source_path(error: &QueryError, root: &Path, relative: &str) -> bool {
    matches!(error, QueryError::SourcePath { path } if *path == root.join(relative))
}

fn utf8(path: &Path) -> String {
    path.to_str().expect("utf-8 path").to_owned()
}

#[test]
fn an_absolute_source_path_is_refused_not_read() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let elsewhere = fixture._directory.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).expect("dir");
    // A reader that followed the row would serve this file: its digest is the
    // row's own.
    let absolute = elsewhere.join("absolute.txt");
    fs::write(&absolute, "Absolute gamma delta.").expect("write");
    let (error, root) = refusal_at(&fixture, &utf8(&absolute), "Absolute gamma delta.");
    assert!(
        is_source_path(&error, &root, &utf8(&absolute)),
        "expected SourcePath for {}, got {error}",
        absolute.display()
    );

    // The refusal is decided on the row's value alone: a location that does
    // not exist is refused the same way, not reported as missing.
    let missing = elsewhere.join("missing.txt");
    let (error, _) = refusal_at(&fixture, &utf8(&missing), "");
    assert!(
        matches!(&error, QueryError::SourcePath { path } if *path == missing),
        "expected SourcePath for {}, got {error}",
        missing.display()
    );
}

#[test]
fn a_parent_component_is_refused_not_resolved() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let outside = fixture._directory.path().join("outside.txt");
    fs::write(&outside, "Outside gamma delta.").expect("write");
    fs::create_dir_all(fixture.tree.join("nested")).expect("dir");
    // `..` is refused by the row's own components, whether it leaves the tree
    // or only climbs out and back in.
    for (relative, served) in [
        ("../outside.txt", "Outside gamma delta."),
        ("nested/../alpha.txt", "Alpha beta."),
    ] {
        let (error, root) = refusal_at(&fixture, relative, served);
        assert!(
            is_source_path(&error, &root, relative),
            "expected SourcePath for {relative:?}, got {error}"
        );
    }
}

#[test]
fn a_directory_named_as_a_source_is_refused_not_read() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    fs::create_dir_all(fixture.tree.join("subdir")).expect("dir");
    // The tree itself (`.`) and the empty value resolve to a directory as
    // well.
    for relative in ["subdir", ".", ""] {
        let (error, root) = refusal_at(&fixture, relative, "");
        assert!(
            is_source_path(&error, &root, relative),
            "expected SourcePath for {relative:?}, got {error}"
        );
    }
}

/// Point the fixture's single document at `relative`, run the query on a
/// thread of its own and return its error with the tree it resolved.
///
/// A reader that opened a FIFO named by the row would block in `open(2)` on a
/// writer that never comes, and nothing can unblock it: the wait is bounded
/// at 20 s, and its end fails the test naming the hang.
#[cfg(unix)]
fn refusal_without_blocking(fixture: &Fixture, relative: &str) -> (QueryError, PathBuf) {
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    rewrite(
        &fixture.index,
        "UPDATE source_files SET path = ?1 WHERE document_id = 1",
        &[&relative],
    );
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let root = index
        .source_dir()
        .expect("a contentless handle has a tree")
        .to_path_buf();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(retrieve(&index, "alpha"));
    });
    let result = match receiver.recv_timeout(Duration::from_secs(20)) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => panic!(
            "retrieve hung for 20 s on {relative:?}: the reader opened the row's file \
             instead of refusing it (opening a FIFO waits for a writer)"
        ),
        Err(RecvTimeoutError::Disconnected) => {
            panic!("the query thread ended without an answer on {relative:?}")
        }
    };
    let error = result.expect_err("the row's source must not be served");
    (error, root)
}

#[cfg(unix)]
#[test]
fn a_fifo_inside_the_tree_is_refused_not_opened() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    // Nothing ever opens the FIFO for writing, so a reader that opened it
    // would block until the process is killed.  `mkfifo` is a command because
    // no dependency of this crate creates one; a host without the command
    // cannot run this test, so it fails instead of skipping.
    let fifo = fixture.tree.join("pipe");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("`mkfifo` is not installed; this test needs it to create a FIFO");
    assert!(
        status.success(),
        "mkfifo {} failed with {status}",
        fifo.display()
    );
    std::os::unix::fs::symlink(&fifo, fixture.tree.join("link")).expect("a link to the FIFO");
    // The row names the FIFO, then a link to it: the file's kind is read
    // through the link, so both are the non-regular file the row must refuse.
    for relative in ["pipe", "link"] {
        let (error, root) = refusal_without_blocking(&fixture, relative);
        assert!(
            is_source_path(&error, &root, relative),
            "expected SourcePath for {relative:?}, got {error}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_symlink_inside_the_tree_is_read_through() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    // The builder follows a link and stores the link's own path with the
    // digest of the file it leads to — the digest this row already holds; the
    // reader must serve that row as the builder read it.
    std::os::unix::fs::symlink(fixture.tree.join("alpha.txt"), fixture.tree.join("link"))
        .expect("a link to the source");
    rewrite(
        &fixture.index,
        "UPDATE source_files SET path = 'link' WHERE document_id = 1",
        &[],
    );
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let hits = retrieve(&index, "alpha").expect("a symlinked source is read as at build time");
    assert_eq!(hits[0].content, "Alpha beta.");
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
fn a_contentless_read_with_the_wrong_tree_is_refused() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let wrong = fixture._directory.path().join("wrong");
    fs::create_dir_all(&wrong).expect("dir");
    fs::write(wrong.join("alpha.txt"), "Gamma delta epsilon.").expect("wrong source");
    let index = open(&fixture.index, Some(&wrong)).expect("open");
    let error = retrieve(&index, "alpha").expect_err("a wrong tree must be refused");
    match error {
        QueryError::SourceChanged { path } => {
            assert!(path.ends_with("alpha.txt"), "got {}", path.display());
        }
        other => panic!("expected SourceChanged, got {other}"),
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_source_is_a_source_io_error() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let path = fixture.tree.join("alpha.txt");
    let mut permissions = fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o000);
    fs::set_permissions(&path, permissions).expect("chmod");
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let restore = || {
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&path, permissions).expect("restore mode");
    };
    // Root (and a filesystem that ignores the mode) can read a `000` file; the
    // unreadable path then cannot be produced, so skip instead of asserting a
    // behaviour the process cannot exercise.
    if fs::read(&path).is_ok() {
        restore();
        return;
    }
    let error = retrieve(&index, "alpha").expect_err("an unreadable source must be refused");
    restore();
    match error {
        QueryError::SourceIo { path, error } => {
            assert!(path.ends_with("alpha.txt"), "got {}", path.display());
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        }
        other => panic!("expected SourceIo, got {other}"),
    }
}

#[test]
fn inverted_spans_are_refused_not_served_as_empty() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    rewrite(&fixture.index, "UPDATE chunks SET spans = '[[9,5]]'", &[]);
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let error = retrieve(&index, "alpha").expect_err("inverted spans must be refused");
    match error {
        QueryError::SourceSpans {
            id,
            start,
            end,
            characters,
        } => {
            assert_eq!((id, start, end, characters), (1, 9, 5, 11));
        }
        other => panic!("expected SourceSpans, got {other}"),
    }
}

#[test]
fn negative_spans_are_a_malformed_row_not_python_indexing() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    rewrite(&fixture.index, "UPDATE chunks SET spans = '[[-5,-1]]'", &[]);
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let error = retrieve(&index, "alpha").expect_err("negative spans must not index from the end");
    assert!(
        matches!(error, QueryError::MalformedRow { column: "spans" }),
        "got {error}"
    );
}

#[test]
fn a_source_changed_between_two_queries_is_refused_by_the_second() {
    let fixture = fixture(&[("alpha.txt", "Alpha beta.")]);
    let index = open(&fixture.index, Some(&fixture.tree)).expect("open");
    let first = retrieve(&index, "alpha").expect("the first query");
    assert_eq!(first[0].content, "Alpha beta.");
    fs::write(fixture.tree.join("alpha.txt"), "Alpha beta!").expect("mutate");
    // The cache is per public query, not per handle: the second query must
    // re-read the file, verify the digest again and refuse.
    let error = retrieve(&index, "alpha").expect_err("the second query must refuse the change");
    assert!(
        matches!(error, QueryError::SourceChanged { .. }),
        "got {error}"
    );
}

#[cfg(unix)]
#[test]
fn a_relative_or_symlinked_tree_resolves_to_the_same_source_dir() {
    let cwd = std::env::current_dir().expect("cwd");
    let directory = tempfile::Builder::new()
        .prefix("sag2-source-rel-")
        .tempdir_in(&cwd)
        .expect("temp dir under cwd");
    let relative_tree = directory
        .path()
        .strip_prefix(&cwd)
        .expect("under cwd")
        .join("sources");
    let absolute_tree = cwd.join(&relative_tree);
    fs::create_dir_all(&absolute_tree).expect("tree");
    fs::write(absolute_tree.join("alpha.txt"), "Alpha beta.").expect("source");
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
        "relative-fixture",
        IndexOptions {
            source_dir: Some(relative_tree.clone()),
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build with a relative tree");
    let symlink = directory.path().join("sources-link");
    std::os::unix::fs::symlink(&absolute_tree, &symlink).expect("symlink");
    let from_relative = open(&index, Some(&relative_tree)).expect("open relative");
    let from_absolute = open(&index, Some(&absolute_tree)).expect("open absolute");
    let from_symlink = open(&index, Some(&symlink)).expect("open symlink");
    let canonical = fs::canonicalize(&absolute_tree).expect("canonical tree");
    for handle in [&from_relative, &from_absolute, &from_symlink] {
        assert_eq!(
            handle.source_dir(),
            Some(canonical.as_path()),
            "a caller path must resolve to the same absolute tree"
        );
    }
    let expected = retrieve(&from_absolute, "alpha").expect("retrieve absolute");
    assert_eq!(
        retrieve(&from_relative, "alpha").expect("retrieve relative"),
        expected
    );
    assert_eq!(
        retrieve(&from_symlink, "alpha").expect("retrieve symlink"),
        expected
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
