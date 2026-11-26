//! A hot rollback journal is a rebuild, not a read error.
//!
//! Two kinds of fixture back the classifier:
//!
//! * the **real** interrupted transaction (`interrupt`): an index is built,
//!   opened read-write, and left mid-`BEGIN IMMEDIATE` while `<db>` and
//!   `<db>-journal` are copied to a new directory.  Nothing is hand-written —
//!   the pair is the state a crash leaves, only the crash is replaced by a
//!   copy — and it is what the rebuild tests replay;
//! * the **classified header** cases: a copy of a clean index with a journal of
//!   1..7 bytes of SQLite's magic, a full-length non-magic header, or a
//!   zero-first-byte journal.  These headers *are* hand-written, because a
//!   crash cannot be asked to tear a header to an exact length.  They are
//!   sound for the classifier's contract, which reads exactly one byte
//!   (`open.rs::is_hot_journal`), but only the 1-byte case is also replayed
//!   through a rebuild — the longer non-magic ones are refused or ignored by
//!   SQLite itself, so they pin classification rather than recovery.
//!
//! A refused write on a hot file is decided on a recovered private copy
//! (`open.rs::hot_journal_verdict`), so a foreign database with a hot journal
//! is refused with its database *and* journal bytes unchanged
//! (`foreign_database.rs`).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sag2_index::{
    decide, inspect, CorpusIndex, Decision, Document, IndexOptions, OpenAction, OpenError, Profile,
    RebuildPolicy, RebuildReason, RUNTIME_VERSIONS,
};

/// SQLite's rollback-journal magic (`pager.c`).
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

const FINGERPRINT: &str = "hot-journal-fixture";

fn options(rebuild: RebuildPolicy) -> IndexOptions {
    IndexOptions {
        rebuild,
        ..IndexOptions::default()
    }
}

fn journal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-journal");
    PathBuf::from(name)
}

/// The names `directory` lists, sorted.
fn listing(directory: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = fs::read_dir(directory)
        .expect("list the directory")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    names.sort();
    names
}

/// A temporary directory this process cannot create an entry in, with its
/// mode restored on every exit path so the directory can still be removed.
#[cfg(unix)]
struct SealedDirectory {
    temp: tempfile::TempDir,
    mode: u32,
}

#[cfg(unix)]
impl SealedDirectory {
    fn seal(temp: tempfile::TempDir) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let mode = fs::metadata(temp.path())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o555))
            .expect("make the directory unwritable");
        SealedDirectory { temp, mode }
    }

    fn path(&self) -> &Path {
        self.temp.path()
    }

    /// Whether the process really cannot create an entry here: root, or a
    /// filesystem that ignores the mode, still can.
    fn is_sealed(&self) -> bool {
        fs::write(self.path().join("probe"), b"probe").is_err()
    }
}

#[cfg(unix)]
impl SealedDirectory {
    /// Put the original mode back, so the directory can be listed and
    /// removed again.
    fn unseal(&self) {
        use std::os::unix::fs::PermissionsExt;

        let _ = fs::set_permissions(self.temp.path(), fs::Permissions::from_mode(self.mode));
    }
}

#[cfg(unix)]
impl Drop for SealedDirectory {
    fn drop(&mut self) {
        self.unseal();
    }
}

/// The fixture corpus.  Owns its rows so [`documents`](Corpus::documents) can
/// lend them as [`Document`]s without leaking.
struct Corpus {
    rows: Vec<(String, String)>,
}

impl Corpus {
    fn new() -> Self {
        Corpus {
            rows: (0..30)
                .map(|index| {
                    (
                        format!("document {index}"),
                        format!(
                            "alpha beta gamma delta epsilon {}",
                            "the river runs past the mill ".repeat(30)
                        ),
                    )
                })
                .collect(),
        }
    }

    fn documents(&self) -> Vec<Document<'_>> {
        self.rows
            .iter()
            .map(|(title, text)| Document {
                title,
                text,
                path: None,
                idx: sag2_index::DocumentIdx::Absent,
            })
            .collect()
    }

    fn len(&self) -> usize {
        self.rows.len()
    }
}

fn build(path: &Path, rebuild: RebuildPolicy) {
    let corpus = Corpus::new();
    let documents = corpus.documents();
    let (index, _) = CorpusIndex::open(path, &documents, FINGERPRINT, options(rebuild))
        .expect("build the index");
    drop(index);
}

/// Leave `source` mid-`BEGIN IMMEDIATE` and copy the hot pair to `destination`.
///
/// `PRAGMA cache_size=2` forces dirtied pages to spill, so the journal holds
/// SQLite's own header and pre-images instead of staying empty.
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
fn a_hot_journal_is_classified_without_writing() {
    let temp = tempfile::tempdir().expect("temp dir");
    let clean = temp.path().join("clean.sqlite");
    build(&clean, RebuildPolicy::Always);
    let hot = temp.path().join("hot.sqlite");
    interrupt(&clean, &hot);

    let journal = journal_path(&hot);
    let before = fs::read(&journal).expect("journal");
    let existing = inspect(&hot).expect("inspect");

    assert!(existing.file_exists);
    assert_eq!(existing.hot_journal.as_deref(), Some(journal.as_path()));
    // The classification short-circuits the read-only inspection: nothing in a
    // mid-write file is trustworthy, and `inspect` must not write.
    assert!(existing.signature.is_none());
    assert_eq!(
        fs::read(&journal).expect("journal after inspect"),
        before,
        "inspect must not touch the hot journal"
    );

    for policy in [RebuildPolicy::OnCorpusChange, RebuildPolicy::Always] {
        match decide(
            policy,
            &existing,
            "another-corpus",
            &RUNTIME_VERSIONS,
            Profile::Sag2ZhV1,
        ) {
            Decision::Rebuild(RebuildReason::HotJournal) => {}
            other => {
                panic!("{policy:?} must rebuild rather than read a mid-write file, got {other:?}")
            }
        }
    }

    match decide(
        RebuildPolicy::Strict,
        &existing,
        "another-corpus",
        &RUNTIME_VERSIONS,
        Profile::Sag2ZhV1,
    ) {
        Decision::Reject(error) => {
            let message = error.to_string();
            assert!(
                message.contains("interrupted transaction") && message.contains("rebuild it"),
                "unexpected message: {message}"
            );
            match error {
                OpenError::HotJournal { journal: found } => assert_eq!(found, journal),
                other => panic!("Strict must refuse with HotJournal, got {other:?}"),
            }
        }
        other => panic!("Strict must refuse a hot journal, got {other:?}"),
    }
}

#[test]
fn rebuilding_a_hot_index_matches_a_clean_build() {
    let temp = tempfile::tempdir().expect("temp dir");
    let clean = temp.path().join("clean.sqlite");
    build(&clean, RebuildPolicy::Always);
    let clean_bytes = fs::read(&clean).expect("clean bytes");
    let hot = temp.path().join("hot.sqlite");
    interrupt(&clean, &hot);
    assert_eq!(
        fs::read(&clean).expect("recovered bytes"),
        clean_bytes,
        "rolling the interrupted transaction back restores the artifact"
    );

    let corpus = Corpus::new();
    let documents = corpus.documents();
    let (index, outcome) = CorpusIndex::open(
        &hot,
        &documents,
        FINGERPRINT,
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("a hot journal is rebuilt, not refused");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    assert_eq!(outcome.rebuilt, Some(RebuildReason::HotJournal));
    assert_eq!(index.statistics().total, corpus.len() as i64);
    drop(index);

    let journal = journal_path(&hot);
    let leftover = fs::metadata(&journal).map(|meta| meta.len()).unwrap_or(0);
    assert_eq!(leftover, 0, "the rebuild must clear the stale journal");

    let db = Connection::open(&hot).expect("open the rebuilt index");
    let check: String = db
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("integrity_check");
    assert_eq!(check, "ok");
    let chunks: i64 = db
        .query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))
        .expect("chunk count");
    assert_eq!(chunks, corpus.len() as i64);
    drop(db);

    // The clean rebuild starts from the same artifact bytes (the rollback
    // restored them above) and only differs in *why* it rebuilt.  A fresh
    // build into a new file is not the comparator: rebuilding over an existing
    // file advances the SQLite header counters differently.
    let baseline = temp.path().join("clean-rebuild.sqlite");
    fs::copy(&clean, &baseline).expect("copy the recovered artifact");
    let (baseline_index, baseline_outcome) = CorpusIndex::open(
        &baseline,
        &documents,
        FINGERPRINT,
        options(RebuildPolicy::Always),
    )
    .expect("clean rebuild");
    assert_eq!(baseline_outcome.action, OpenAction::Rebuilt);
    drop(baseline_index);
    assert_eq!(
        fs::read(&hot).expect("rebuilt bytes"),
        fs::read(&baseline).expect("clean bytes"),
        "a rebuild after a hot journal must be byte-identical to a clean rebuild"
    );
}

#[test]
fn a_zero_length_journal_stays_inert() {
    let temp = tempfile::tempdir().expect("temp dir");
    let clean = temp.path().join("clean.sqlite");
    build(&clean, RebuildPolicy::Always);

    // The residue of a clean `TRUNCATE`-mode commit: no header, not hot.
    let journal = journal_path(&clean);
    assert_eq!(
        fs::metadata(&journal)
            .expect("a clean build leaves the journal file behind")
            .len(),
        0
    );

    let existing = inspect(&clean).expect("inspect");
    assert_eq!(existing.hot_journal, None);
    let signature = existing.signature.clone().expect("signature");
    assert!(
        matches!(
            decide(
                RebuildPolicy::OnCorpusChange,
                &existing,
                &signature,
                &RUNTIME_VERSIONS,
                Profile::Sag2ZhV1
            ),
            Decision::Reuse
        ),
        "a zero-length journal must not trigger a rebuild"
    );

    let corpus = Corpus::new();
    let documents = corpus.documents();
    let (_, outcome) = CorpusIndex::open(
        &clean,
        &documents,
        FINGERPRINT,
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("an idle journal is not an error");
    assert_eq!(outcome.action, OpenAction::Reused);
    assert_eq!(outcome.rebuilt, None);
}

/// A guard for the fixture itself: journal recovery happens on a write-capable
/// open, which is what a rebuild uses.
#[test]
fn a_read_only_open_of_the_hot_pair_reports_the_dedicated_error() {
    let temp = tempfile::tempdir().expect("temp dir");
    let clean = temp.path().join("clean.sqlite");
    build(&clean, RebuildPolicy::Always);
    let hot = temp.path().join("hot.sqlite");
    interrupt(&clean, &hot);

    let existing = inspect(&hot).expect("inspect");
    let signature = existing.signature.clone().unwrap_or_default();
    match sag2_index::open_readonly(&hot, &signature, Profile::Sag2ZhV1, Default::default()) {
        Err(OpenError::HotJournal { journal }) => assert_eq!(journal, journal_path(&hot)),
        other => panic!("read-only open of a hot pair must be refused, got {other:?}"),
    }

    // Nothing wrote: the journal still starts with SQLite's magic.
    let mut header = [0_u8; 8];
    fs::File::open(journal_path(&hot))
        .expect("journal")
        .read_exact(&mut header)
        .expect("header");
    assert_eq!(header, JOURNAL_MAGIC);
}

/// A hot journal is verified on a copy beside the index, so a parent
/// directory that refuses a new entry is the copy's own failure: typed, with
/// the location and the OS error, not a refusal that names neither.
#[cfg(unix)]
#[test]
fn an_unwritable_index_directory_is_a_verify_copy_error() {
    let temp = tempfile::tempdir().expect("temp dir");
    let clean = temp.path().join("clean.sqlite");
    build(&clean, RebuildPolicy::Always);
    let hot = temp.path().join("hot.sqlite");
    interrupt(&clean, &hot);
    let index_before = fs::read(&hot).expect("the index bytes");
    let journal_before = fs::read(journal_path(&hot)).expect("the journal bytes");
    let before = listing(temp.path());
    let parent = temp.path().to_path_buf();
    let sealed = SealedDirectory::seal(temp);
    if !sealed.is_sealed() {
        eprintln!(
            "skipping: this process can create a file in a 0o555 directory, \
             so an unwritable index directory cannot be produced"
        );
        return;
    }

    let corpus = Corpus::new();
    let documents = corpus.documents();
    let error = CorpusIndex::open(
        &hot,
        &documents,
        FINGERPRINT,
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect_err("a hot journal whose verification copy cannot be made is refused");
    match &error {
        OpenError::VerifyCopy { path, source } => {
            assert_eq!(
                path.parent(),
                Some(parent.as_path()),
                "the failed location is beside the index: {}",
                path.display()
            );
            assert_eq!(source.kind(), std::io::ErrorKind::PermissionDenied);
            let message = error.to_string();
            assert!(
                message.contains(&path.display().to_string())
                    && message.contains(&source.to_string()),
                "the message names the location and the cause: {message}"
            );
            let cause = std::error::Error::source(&error).expect("VerifyCopy reports its cause");
            assert_eq!(cause.to_string(), source.to_string());
        }
        other => panic!("expected VerifyCopy, got {other}"),
    }
    sealed.unseal();
    assert_eq!(
        listing(&parent),
        before,
        "a copy that could not be made leaves nothing beside the index"
    );
    assert_eq!(fs::read(&hot).expect("the index bytes after"), index_before);
    assert_eq!(
        fs::read(journal_path(&hot)).expect("the journal bytes after"),
        journal_before
    );
}

/// The copy beside the index is removed on the way out, whatever the verdict.
#[test]
fn a_verification_copy_leaves_nothing_behind() {
    let temp = tempfile::tempdir().expect("temp dir");
    let clean = temp.path().join("clean.sqlite");
    build(&clean, RebuildPolicy::Always);
    let hot = temp.path().join("hot.sqlite");
    interrupt(&clean, &hot);
    let before = listing(temp.path());

    let corpus = Corpus::new();
    let documents = corpus.documents();
    let (index, outcome) = CorpusIndex::open(
        &hot,
        &documents,
        FINGERPRINT,
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("a hot journal is rebuilt, not refused");
    assert_eq!(outcome.rebuilt, Some(RebuildReason::HotJournal));
    drop(index);

    assert_eq!(
        listing(temp.path()),
        before,
        "the directory beside the index must be gone once the open returns"
    );
}

/// `RebuildPolicy::Strict` refuses a hot journal without consulting the
/// verdict, so it never makes the copy: on a location that refuses a new
/// entry it still reports its own error, not the copy's.
#[cfg(unix)]
#[test]
fn a_strict_open_of_a_hot_pair_needs_no_copy() {
    let temp = tempfile::tempdir().expect("temp dir");
    let clean = temp.path().join("clean.sqlite");
    build(&clean, RebuildPolicy::Always);
    let hot = temp.path().join("hot.sqlite");
    interrupt(&clean, &hot);
    let before = listing(temp.path());
    let parent = temp.path().to_path_buf();
    let sealed = SealedDirectory::seal(temp);
    if !sealed.is_sealed() {
        eprintln!(
            "skipping: this process can create a file in a 0o555 directory, \
             so an unwritable index directory cannot be produced"
        );
        return;
    }

    let corpus = Corpus::new();
    let documents = corpus.documents();
    let error = CorpusIndex::open(
        &hot,
        &documents,
        FINGERPRINT,
        options(RebuildPolicy::Strict),
    )
    .expect_err("Strict never writes a hot journal");
    sealed.unseal();
    assert_eq!(
        listing(&parent),
        before,
        "Strict leaves nothing beside the index"
    );
    match error {
        OpenError::HotJournal { journal } => assert_eq!(journal, journal_path(&hot)),
        other => panic!("Strict must refuse a hot journal with HotJournal, got {other}"),
    }
}

/// SQLite's hot test is one byte wide (`sqlite3.c:63254-63257`: read one byte,
/// hot when it is non-zero).  Our classifier must be a superset of that test,
/// or a header torn to 1..7 bytes reads as cold and the read-only open fails
/// with a raw `SQLITE_READONLY_ROLLBACK` instead of
/// [`OpenError::HotJournal`] / [`RebuildReason::HotJournal`].
#[test]
fn a_truncated_or_non_magic_journal_header_is_hot_when_sqlite_says_so() {
    let temp = tempfile::tempdir().expect("temp dir");
    let clean = temp.path().join("clean.sqlite");
    build(&clean, RebuildPolicy::Always);
    let existing = inspect(&clean).expect("inspect");
    let signature = existing.signature.expect("signature");
    let database = fs::read(&clean).expect("database bytes");

    // A header torn by a crash mid-write: 1..=7 bytes of SQLite's own magic.
    let mut torn = Vec::new();
    for length in 1..=7 {
        let hot = temp.path().join(format!("truncated-{length}.sqlite"));
        fs::write(&hot, &database).expect("copy the database");
        let journal = journal_path(&hot);
        fs::write(&journal, &JOURNAL_MAGIC[..length]).expect("write the torn journal");
        torn.push(hot.clone());

        let existing = inspect(&hot).expect("inspect");
        assert_eq!(
            existing.hot_journal.as_deref(),
            Some(journal.as_path()),
            "a {length}-byte header starting with the magic is hot"
        );
        match decide(
            RebuildPolicy::Strict,
            &existing,
            &signature,
            &RUNTIME_VERSIONS,
            Profile::Sag2ZhV1,
        ) {
            Decision::Reject(OpenError::HotJournal { journal: found }) => {
                assert_eq!(found, journal)
            }
            other => panic!("Strict must report a {length}-byte hot journal, got {other:?}"),
        }
        for policy in [RebuildPolicy::OnCorpusChange, RebuildPolicy::Always] {
            assert!(
                matches!(
                    decide(
                        policy,
                        &existing,
                        &signature,
                        &RUNTIME_VERSIONS,
                        Profile::Sag2ZhV1
                    ),
                    Decision::Rebuild(RebuildReason::HotJournal)
                ),
                "{policy:?} must rebuild a {length}-byte hot journal"
            );
        }
    }

    // A full-length journal whose header is *not* the magic: SQLite reads the
    // first byte only, so a foreign or overwritten journal is hot as well.
    let foreign = temp.path().join("foreign-header.sqlite");
    fs::write(&foreign, &database).expect("copy the database");
    let journal = journal_path(&foreign);
    fs::write(
        &journal,
        [0x01_u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09],
    )
    .expect("journal");
    let existing = inspect(&foreign).expect("inspect");
    assert_eq!(
        existing.hot_journal.as_deref(),
        Some(journal.as_path()),
        "a non-magic header with a non-zero first byte is hot to SQLite"
    );
    match decide(
        RebuildPolicy::Strict,
        &existing,
        &signature,
        &RUNTIME_VERSIONS,
        Profile::Sag2ZhV1,
    ) {
        Decision::Reject(OpenError::HotJournal { journal: found }) => assert_eq!(found, journal),
        other => panic!("Strict must refuse a non-magic hot header, got {other:?}"),
    }

    // A zero first byte is `first != 0` false at every length, even when the
    // bytes after it are non-zero: the journal has no header to play back.
    for length in [1_usize, 7, 8, 16] {
        let inert = temp.path().join(format!("inert-{length}.sqlite"));
        fs::write(&inert, &database).expect("copy the database");
        let mut bytes = vec![0_u8; length];
        for (offset, byte) in bytes.iter_mut().enumerate().skip(1) {
            *byte = offset as u8 | 1;
        }
        fs::write(journal_path(&inert), &bytes).expect("journal");
        let existing = inspect(&inert).expect("inspect");
        assert_eq!(existing.hot_journal, None, "a zero first byte is not hot");
        assert!(
            matches!(
                decide(
                    RebuildPolicy::OnCorpusChange,
                    &existing,
                    &signature,
                    &RUNTIME_VERSIONS,
                    Profile::Sag2ZhV1
                ),
                Decision::Reuse
            ),
            "a {length}-byte inert journal must not force a rebuild"
        );
    }

    // The permissive policy recovers a torn pair instead of failing at the
    // first statement; SQLite reads a truncated header as an empty journal.
    let corpus = Corpus::new();
    let documents = corpus.documents();
    let (_, outcome) = CorpusIndex::open(
        &torn[0],
        &documents,
        FINGERPRINT,
        options(RebuildPolicy::OnCorpusChange),
    )
    .expect("a truncated journal is rebuilt, not refused");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    assert_eq!(outcome.rebuilt, Some(RebuildReason::HotJournal));
}
