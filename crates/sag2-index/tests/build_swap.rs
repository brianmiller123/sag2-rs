//! B2: an opt-in rebuild-and-swap keeps the previous artifact readable.
//!
//! The in-place builder rewrites the destination inside its own transaction, so
//! the destination is mid-write (a hot rollback journal) for the length of the
//! build and a read-only open of it is refused.  `build_swap` builds a fresh
//! artifact at a `.<name>.tmp-<pid>-<n>` sibling and installs it with one
//! `rename(2)`.  These tests pin the contract that makes the swap worth having:
//!
//! * a handle opened before the swap keeps its old inode and keeps answering
//!   the old corpus (the pool's identity check does not misclassify it as
//!   `IndexReplaced`), while a new open sees the new rows;
//! * the destination stays readable *while* the replacement builds;
//! * a failed build leaves the old index byte-identical and removes the temp;
//! * a swapped artifact is searchable and deterministic (a fresh build's
//!   bytes, not an in-place rebuild's);
//! * a destination that already has a hot journal is recovered in place.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use rusqlite::Connection;
use sag2_index::{
    build_swap, build_swap_with, open_recorded, BuildControl, BuildError, BuildHandle,
    BuildProgress, BuildStage, CorpusIndex, Document, DocumentIdx, IndexOptions, OpenAction,
    OpenError, QueryError, QueryOptions, RebuildPolicy, RebuildReason, RUNTIME_VERSIONS,
};

/// Three documents, every one containing `alpha`.
const A: &[(&str, &str)] = &[
    ("Müller", "alpha beta gamma delta"),
    ("Beta", "alpha alpha beta gamma"),
    ("Gamma", "beta gamma delta alpha"),
];

/// Four documents, none containing `alpha`, so a stale answer is visibly from
/// the other corpus rather than a different score.
const B: &[(&str, &str)] = &[
    ("Epsilon", "epsilon zeta eta theta"),
    ("Zeta", "epsilon epsilon zeta eta"),
    ("Eta", "zeta eta theta epsilon"),
    ("Theta", "theta epsilon zeta eta"),
];

fn documents<'a>(rows: &'a [(&'a str, &'a str)]) -> Vec<Document<'a>> {
    rows.iter()
        .map(|(title, text)| Document {
            title,
            text,
            path: None,
            idx: DocumentIdx::Absent,
        })
        .collect()
}

fn options(rebuild: RebuildPolicy) -> IndexOptions {
    IndexOptions {
        rebuild,
        ..IndexOptions::default()
    }
}

/// One read connection, so the identity check is exercised on one epoch.
fn one_worker() -> QueryOptions {
    QueryOptions {
        workers: 1,
        ..QueryOptions::default()
    }
}

fn journal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-journal");
    PathBuf::from(name)
}

/// The `.<name>.tmp-<pid>-<n>` artifacts left in `directory`.
fn swap_leftovers(directory: &Path) -> Vec<std::ffi::OsString> {
    fs::read_dir(directory)
        .expect("list the directory")
        .map(|entry| entry.expect("entry").file_name())
        .filter(|name| name.to_string_lossy().contains(".tmp-"))
        .collect()
}

fn alpha(index: &CorpusIndex) -> Vec<sag2_index::Hit> {
    index
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("alpha query")
}

fn epsilon(index: &CorpusIndex) -> Vec<sag2_index::Hit> {
    index
        .retrieve("\"epsilon\"", &BTreeSet::new(), 10, None)
        .expect("epsilon query")
}

/// Build corpus A at `path` with the in-place builder.
fn build_a(path: &Path) {
    let a = documents(A);
    let (built, _) = CorpusIndex::open(path, &a, "corpus-a", options(RebuildPolicy::Always))
        .expect("build corpus A");
    drop(built);
}

#[test]
fn a_reader_open_across_a_swap_keeps_the_old_corpus() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    build_a(&path);

    let reader = open_recorded(&path, None, one_worker()).expect("open corpus A");
    let before = alpha(&reader);
    assert!(!before.is_empty(), "the fixture query must match corpus A");
    let old_total = reader.statistics().total;

    let b = documents(B);
    let (swapped, outcome) =
        CorpusIndex::open_swap(&path, &b, "corpus-b", options(RebuildPolicy::Always))
            .expect("swap corpus B in");
    assert_eq!(outcome.action, OpenAction::Rebuilt);

    // The old handle keeps its descriptor on the old inode: the epoch it
    // samples cannot move, so the pool's identity check accepts it and it
    // serves the old corpus instead of `IndexReplaced`.
    assert_eq!(alpha(&reader), before, "the old handle keeps corpus A");
    assert!(epsilon(&reader).is_empty(), "corpus A has no epsilon");
    assert_eq!(reader.statistics().total, old_total);

    // A handle opened after the rename sees corpus B.
    assert!(
        epsilon(&swapped).len() >= 4,
        "the swapped-in index answers corpus B"
    );
    assert!(alpha(&swapped).is_empty(), "corpus B has no alpha");
    let fresh = open_recorded(&path, None, one_worker()).expect("reopen the swapped path");
    assert_eq!(fresh.statistics().total, swapped.statistics().total);
    assert!(!epsilon(&fresh).is_empty());
    assert!(alpha(&fresh).is_empty());
}

#[test]
fn a_cold_builder_handle_refuses_a_swap_before_its_first_query() {
    // `CorpusIndex::open` returns a cold pool, so the handle has no descriptor
    // on the old inode.  Its one-time warm must compare the identity it
    // validated against the file now at the path and refuse rather than pair
    // old statistics with the new rows.
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let a = documents(A);
    let (cold, _) = CorpusIndex::open(&path, &a, "corpus-a", options(RebuildPolicy::Always))
        .expect("build corpus A");

    let b = documents(B);
    let _ = CorpusIndex::open_swap(&path, &b, "corpus-b", options(RebuildPolicy::Always))
        .expect("swap corpus B in");

    match cold.retrieve("\"alpha\"", &BTreeSet::new(), 10, None) {
        Err(QueryError::Pool(OpenError::IndexReplaced { field })) => {
            assert_eq!(field, "fingerprint");
        }
        other => panic!("a cold handle must refuse the swapped file, got {other:?}"),
    }
}

#[test]
fn the_destination_stays_readable_while_a_swap_builds() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    build_a(&path);
    let before = fs::read(&path).expect("the old artifact bytes");

    let handle = BuildHandle::new();
    let (started_tx, started_rx) = mpsc::channel();
    let b = documents(B);

    std::thread::scope(|scope| {
        let builder = scope.spawn(|| {
            let mut progress = |event: BuildProgress| {
                if event.stage == BuildStage::Inserting {
                    // Hold the build just before its commit checkpoint; the
                    // replacement is still a temp and the destination has not
                    // been touched.
                    handle.pause();
                    let _ = started_tx.send(());
                }
            };
            build_swap_with(
                &path,
                &b,
                "corpus-b",
                &options(RebuildPolicy::Always),
                &RUNTIME_VERSIONS,
                None,
                BuildControl {
                    handle: Some(&handle),
                    progress: &mut progress,
                },
            )
        });

        started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the swap build reaches its insert phase");
        // Mid-build the destination is the untouched old artifact: no hot
        // journal, no partial file, and a read-only open answers.
        assert_eq!(
            fs::read(&path).expect("destination during the build"),
            before,
            "the destination is never mid-write during a swap build"
        );
        let reader =
            open_recorded(&path, None, one_worker()).expect("the destination stays readable");
        assert!(!alpha(&reader).is_empty(), "the old corpus still answers");
        drop(reader);

        handle.resume();
        builder
            .join()
            .expect("the builder thread does not panic")
            .expect("the swap build commits");
    });

    assert!(swap_leftovers(directory.path()).is_empty());
    let fresh = open_recorded(&path, None, one_worker()).expect("the swapped path opens");
    assert!(!epsilon(&fresh).is_empty());
}

#[test]
fn a_failed_swap_leaves_the_old_index_intact_and_cleans_up() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    build_a(&path);
    let before = fs::read(&path).expect("the old artifact bytes");
    let old_total = open_recorded(&path, None, one_worker())
        .expect("open the old index")
        .statistics()
        .total;

    let broken = [Document {
        title: "broken",
        text: "",
        path: None,
        idx: DocumentIdx::Absent,
    }];
    let error = build_swap(
        &path,
        &broken,
        "corpus-broken",
        &options(RebuildPolicy::Always),
        &RUNTIME_VERSIONS,
        None,
    )
    .expect_err("an empty document fails the build");
    assert!(
        matches!(error, BuildError::EmptyDocument { position: 0 }),
        "the typed build failure reaches the caller: {error:?}"
    );

    assert_eq!(
        fs::read(&path).expect("the old artifact after the failure"),
        before,
        "a failed swap must not touch the destination"
    );
    assert!(
        swap_leftovers(directory.path()).is_empty(),
        "a failed swap removes its temporary: {:?}",
        swap_leftovers(directory.path())
    );
    let reopened = open_recorded(&path, None, one_worker()).expect("the old index still opens");
    assert_eq!(reopened.statistics().total, old_total);
    assert!(!alpha(&reopened).is_empty());
    assert!(epsilon(&reopened).is_empty());
}

#[test]
fn a_swapped_artifact_is_searchable_and_deterministic() {
    let directory = tempfile::tempdir().expect("temp dir");
    let fresh_path = directory.path().join("fresh.sqlite");
    let swapped_path = directory.path().join("swapped.sqlite");
    let a = documents(A);

    // A fresh build into a new file and a swap into a new file are the same
    // artifact: both start from an empty database, so the swap carries fresh
    // bytes (an in-place rebuild advances SQLite's header counters).
    let (fresh, _) = CorpusIndex::open(&fresh_path, &a, "corpus-a", options(RebuildPolicy::Always))
        .expect("fresh build");
    let fresh_total = fresh.statistics().total;
    drop(fresh);
    let (swapped, outcome) = CorpusIndex::open_swap(
        &swapped_path,
        &a,
        "corpus-a",
        options(RebuildPolicy::Always),
    )
    .expect("swap build");
    assert_eq!(outcome.action, OpenAction::Built);
    assert_eq!(swapped.statistics().total, fresh_total);
    drop(swapped);
    assert_eq!(
        fs::read(&swapped_path).expect("swapped bytes"),
        fs::read(&fresh_path).expect("fresh bytes"),
        "a swap into a new path writes the fresh-build artifact"
    );

    let reopened = open_recorded(&swapped_path, None, one_worker()).expect("open the swap");
    assert!(
        !alpha(&reopened).is_empty(),
        "the swapped artifact is searchable"
    );
    drop(reopened);

    // Rebuilding the same corpus through a swap is byte-deterministic.
    let first = fs::read(&swapped_path).expect("first swapped bytes");
    let (again, outcome) = CorpusIndex::open_swap(
        &swapped_path,
        &a,
        "corpus-a",
        options(RebuildPolicy::Always),
    )
    .expect("repeat the swap");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    drop(again);
    assert_eq!(
        fs::read(&swapped_path).expect("second swapped bytes"),
        first,
        "a repeated swap of the same corpus is byte-identical"
    );
}

/// SQLite's rollback-journal magic (`pager.c`).
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// Leave `source` mid-`BEGIN IMMEDIATE` and copy the hot pair to `destination`.
///
/// The same fixture `hot_journal.rs` uses: the copied pair is the state a
/// crash leaves, only the crash is replaced by a copy.
fn interrupt(source: &Path, destination: &Path) {
    let db = Connection::open(source).expect("open read-write");
    db.execute_batch("PRAGMA journal_mode=TRUNCATE; PRAGMA cache_size=2;")
        .expect("build pragmas");
    db.execute_batch(
        "BEGIN IMMEDIATE;
         UPDATE chunks SET content = content || ' interrupted';
         UPDATE chunk_fts SET body = body;",
    )
    .expect("interrupted write");

    let journal = journal_path(source);
    let bytes = fs::read(&journal).expect("journal while the transaction is open");
    assert!(
        bytes.len() > JOURNAL_MAGIC.len(),
        "the journal must hold SQLite's header and pre-images, got {} bytes",
        bytes.len()
    );
    assert_eq!(&bytes[..JOURNAL_MAGIC.len()], &JOURNAL_MAGIC);
    fs::copy(source, destination).expect("copy the database");
    fs::copy(&journal, journal_path(destination)).expect("copy the journal");
    // Dropping the connection rolls the *source* back; the copies keep the
    // mid-transaction state SQLite would have found after a crash.
    drop(db);
}

#[test]
fn a_hot_journal_destination_is_recovered_in_place() {
    let directory = tempfile::tempdir().expect("temp dir");
    let clean = directory.path().join("clean.sqlite");
    build_a(&clean);
    let hot = directory.path().join("hot.sqlite");
    interrupt(&clean, &hot);

    let a = documents(A);
    let (index, outcome) =
        CorpusIndex::open_swap(&hot, &a, "corpus-a", options(RebuildPolicy::OnCorpusChange))
            .expect("a swap recovers a hot-journal destination");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    assert_eq!(outcome.rebuilt, Some(RebuildReason::HotJournal));
    drop(index);

    // The in-place recovery cleared the journal and left no temp behind.
    let leftover = fs::metadata(journal_path(&hot))
        .map(|meta| meta.len())
        .unwrap_or(0);
    assert_eq!(leftover, 0, "the recovery must clear the stale journal");
    assert!(swap_leftovers(directory.path()).is_empty());
    let reopened = open_recorded(&hot, None, one_worker()).expect("the recovered index opens");
    assert!(!alpha(&reopened).is_empty());
}

#[test]
fn a_file_with_a_cleared_journal_is_readable_after_a_swap() {
    // A swap must not leave the *new* artifact paired with the old artifact's
    // journal: `open_recorded` + queries run the same `inspect`/hot-journal
    // classification the CLI search path uses.
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    build_a(&path);
    assert_eq!(
        fs::metadata(journal_path(&path))
            .expect("a clean build leaves its zero-byte journal")
            .len(),
        0
    );

    let b = documents(B);
    CorpusIndex::open_swap(&path, &b, "corpus-b", options(RebuildPolicy::Always))
        .expect("swap corpus B in");
    let journal = journal_path(&path);
    let length = fs::metadata(&journal).map(|meta| meta.len()).unwrap_or(0);
    assert_eq!(length, 0, "no hot journal is left beside the swapped index");

    let mut first = [0_u8; 1];
    let read = fs::File::open(&journal)
        .and_then(|mut file| file.read_exact(&mut first))
        .is_ok();
    assert!(
        !read || first[0] == 0,
        "the journal beside the swap is inert"
    );
}
