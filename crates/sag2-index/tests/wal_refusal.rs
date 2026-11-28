//! A write-ahead-log index is refused before SQLite opens it (CVE-2026-119375).
//!
//! The builder writes rollback-journal indexes only, so an index that is in
//! WAL mode, or has a `-wal` beside it, came from someone else.  The bundled
//! SQLite 3.50.2 opens such a file without an error — it reports a rollback
//! database with a `-wal` beside it as `journal_mode=wal`, and a read-only open
//! of a WAL-mode file creates the `-wal` and `-shm` it wants to see — and a
//! WAL whose page size differs from the database's makes it hand out the
//! unread tail of a page buffer as page content.  So the refusal has to come
//! first, and it has to leave the directory as it found it: every test records
//! the listing with every file's digest before the open and compares it after.
//!
//! The fixtures are real databases.  A WAL-mode index is a copy of a built
//! index switched over with `PRAGMA journal_mode=WAL` (the last connection
//! checkpoints the WAL away, which leaves the header bytes and no `-wal`, the
//! case the header check is for); the `-wal` beside a rollback index is
//! hand-written because no SQLite writes a WAL beside a rollback-journal
//! database — the 32-byte header announcing another page size is the shape
//! the refusal reads, and the open it guards never gets as far as its frames.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sag2_index::{
    inspect, open_readonly, CorpusIndex, Document, DocumentIdx, IndexOptions, OpenError, Profile,
    QueryError, QueryOptions, RebuildPolicy,
};
use sha2::{Digest, Sha256};

const FINGERPRINT: &str = "wal-refusal-fixture";

const CORPUS: [(&str, &str); 3] = [
    ("Anchor", "Alice Paul birthplace."),
    ("Project Aurora", "Bob Smith bridge target."),
    ("Mill", "the river runs past the mill "),
];

/// [`CORPUS`] as the documents the builder takes.
fn documents() -> Vec<Document<'static>> {
    CORPUS
        .iter()
        .map(|&(title, text)| Document {
            title,
            text,
            path: None,
            idx: DocumentIdx::Absent,
        })
        .collect()
}

fn build(path: &Path) {
    CorpusIndex::open(
        path,
        &documents(),
        FINGERPRINT,
        IndexOptions {
            index_workers: 1,
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the index");
}

/// A built index in its own directory under `temp`, and the signature a
/// read-only open expects for it.
fn built(temp: &Path, name: &str) -> (PathBuf, String) {
    let built = temp.join("built.sqlite");
    build(&built);
    let expected = inspect(&built)
        .expect("inspect the built index")
        .signature
        .expect("the built index records its signature");
    let directory = temp.join(name);
    fs::create_dir(&directory).expect("create the directory");
    let index = directory.join("index.sqlite");
    fs::copy(&built, &index).expect("copy the index");
    (index, expected)
}

/// `<path><suffix>`: the `-wal` or `-shm` SQLite derives from the file name.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// `name  len  sha256` for every entry of `directory`, sorted by name.
fn listing(directory: &Path) -> Vec<String> {
    let mut lines: Vec<String> = fs::read_dir(directory)
        .expect("list the directory")
        .map(|entry| {
            let entry = entry.expect("entry");
            let bytes = fs::read(entry.path()).expect("read the entry");
            format!(
                "{}  {}  {:x}",
                entry.file_name().to_string_lossy(),
                bytes.len(),
                Sha256::digest(&bytes)
            )
        })
        .collect();
    lines.sort();
    lines
}

/// A WAL header announcing a page size the index does not have, then zeros to
/// one page.
fn write_wal_with_another_page_size(index: &Path, wal: &Path) {
    let header = fs::read(index).expect("read the index");
    let page_size = u32::from(u16::from_be_bytes([header[16], header[17]]));
    let other = if page_size == 1024 { 4096 } else { 1024 };
    let mut bytes = Vec::new();
    for word in [0x377f_0682_u32, 3007000, other] {
        bytes.extend_from_slice(&word.to_be_bytes());
    }
    bytes.resize(32 + other as usize, 0);
    fs::write(wal, bytes).expect("write the -wal");
}

/// Switch `path` to WAL mode on a write-capable connection and close it.
fn switch_to_wal(path: &Path) {
    let db = Connection::open(path).expect("open read-write");
    let journal: String = db
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .expect("switch to WAL");
    assert_eq!(journal, "wal");
}

/// `-wal` beside a rollback index: `inspect` and the read-only open both
/// refuse it, and nothing in the directory moves.
#[test]
fn a_wal_beside_a_rollback_index_is_refused_and_nothing_is_written() {
    let temp = tempfile::tempdir().expect("temp dir");
    let (index, expected) = built(temp.path(), "beside");
    let wal = sibling(&index, "-wal");
    write_wal_with_another_page_size(&index, &wal);
    let before = listing(&temp.path().join("beside"));
    assert_eq!(before.len(), 2, "the index and the -wal: {before:?}");

    match inspect(&index) {
        Err(OpenError::WalBeside { path, wal: found }) => {
            assert_eq!(path, index);
            assert_eq!(found, wal);
        }
        other => panic!("inspect must refuse the pair, got {:?}", other.map(|_| ())),
    }
    match open_readonly(
        &index,
        &expected,
        Profile::Sag2ZhV1,
        QueryOptions::default(),
    ) {
        Err(OpenError::WalBeside { path, wal: found }) => {
            assert_eq!(path, index);
            assert_eq!(found, wal);
        }
        other => panic!(
            "a read-only open must refuse the pair, got {:?}",
            other.map(|_| ())
        ),
    }

    // Neither the `-wal` nor a `-shm` appeared or changed.
    assert_eq!(listing(&temp.path().join("beside")), before);
}

/// A WAL-mode index without a `-wal`: `inspect` and the read-only open both
/// refuse it, and the file keeps its bytes.  Without the refusal the read-only
/// open would succeed and create a `-wal` and a `-shm` beside the index.
#[test]
fn a_wal_mode_index_is_refused_and_the_file_is_untouched() {
    let temp = tempfile::tempdir().expect("temp dir");
    let (index, expected) = built(temp.path(), "mode");
    switch_to_wal(&index);

    // The precondition of the case.
    let header = fs::read(&index).expect("read the index");
    assert_eq!(&header[18..20], &[2, 2], "the copy is in WAL mode");
    assert!(
        !sibling(&index, "-wal").exists() && !sibling(&index, "-shm").exists(),
        "the last connection checkpointed the copy's WAL away"
    );
    let before = listing(&temp.path().join("mode"));
    assert_eq!(before.len(), 1, "the index alone: {before:?}");

    match inspect(&index) {
        Err(OpenError::WalMode { path }) => assert_eq!(path, index),
        other => panic!("inspect must refuse the file, got {:?}", other.map(|_| ())),
    }
    match open_readonly(
        &index,
        &expected,
        Profile::Sag2ZhV1,
        QueryOptions::default(),
    ) {
        Err(OpenError::WalMode { path }) => assert_eq!(path, index),
        other => panic!(
            "a read-only open must refuse the file, got {:?}",
            other.map(|_| ())
        ),
    }

    assert_eq!(listing(&temp.path().join("mode")), before);
}
/// A `-wal` placed beside the index after a builder entry point returned it.
/// That entry point leaves the reader pool cold, so the first query is the
/// open: it refuses the pair, and neither the `-wal` nor the index moves.
/// Without the refusal in the pool's own open the query would read the pair
/// as a WAL database and write a `-shm` beside it.
#[test]
fn a_wal_placed_after_a_build_is_refused_by_the_first_query() {
    let temp = tempfile::tempdir().expect("temp dir");
    let directory = temp.path().join("late");
    fs::create_dir(&directory).expect("create the directory");
    let index = directory.join("index.sqlite");
    let (built, _) = CorpusIndex::open(
        &index,
        &documents(),
        FINGERPRINT,
        IndexOptions {
            index_workers: 1,
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the index");

    // The precondition of the case: no `-wal` or `-shm` when the builder
    // returned — the `-wal` arrives only now — and it is the one entry that
    // joins the directory.
    let names = listing(&directory);
    assert!(
        !sibling(&index, "-wal").exists() && !sibling(&index, "-shm").exists(),
        "the builder leaves no -wal or -shm: {names:?}"
    );
    let wal = sibling(&index, "-wal");
    write_wal_with_another_page_size(&index, &wal);
    let before = listing(&directory);
    assert_eq!(before.len(), names.len() + 1, "the -wal joined: {before:?}");

    match built.retrieve("\"anchor\" OR \"birthplace\"", &BTreeSet::new(), 7, None) {
        Err(QueryError::Pool(OpenError::WalBeside { path, wal: found })) => {
            assert_eq!(path, index);
            assert_eq!(found, wal);
        }
        other => panic!(
            "the first query must refuse the pair, got {:?}; the directory after it: {:?}",
            other.map(|_| ()),
            listing(&directory)
        ),
    }

    // Neither the `-wal` nor a `-shm` appeared or changed.
    assert_eq!(listing(&directory), before);
}

/// The builder's invariant: a built index is a rollback-journal database, and
/// no `-wal` or `-shm` sits beside it.
#[test]
fn a_built_index_is_a_rollback_journal_database() {
    let temp = tempfile::tempdir().expect("temp dir");
    let index = temp.path().join("index.sqlite");
    build(&index);

    let header = fs::read(&index).expect("read the index");
    assert_eq!(
        &header[18..20],
        &[1, 1],
        "the builder writes bytes 18 and 19 as 1"
    );
    let entries = listing(temp.path());
    assert!(
        entries
            .iter()
            .all(|entry| !entry.contains("-wal") && !entry.contains("-shm")),
        "no -wal or -shm beside a built index: {entries:?}"
    );
}
