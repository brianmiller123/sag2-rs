//! The forensic reads of an existing index file: which tables and metadata rows it
//! carries, whose it is, and the hot-journal and write-ahead-log states refused
//! before the decision table runs.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::signature::has_expected_format;

use super::error::OpenError;
use super::SQLITE_VERSION;

/// Distinguishes the verification directories of concurrent opens in this process.
static RECOVERY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// What is already on disk, as far as the decision table cares.
#[derive(Debug, Clone, Default)]
pub struct ExistingIndex {
    /// Whether the path exists at all.
    pub file_exists: bool,
    /// The sibling `<path>-journal` when it is a live SQLite rollback journal.
    ///
    /// Its presence means a transaction was interrupted: the database pages on
    /// disk are mid-write, and only a write-capable open can roll them back.
    /// [`inspect`] never writes, so it reports the journal by path instead of
    /// recovering; the decision table turns that into a rebuild or a refusal.
    /// A zero-length journal (the residue of a clean `TRUNCATE`-mode commit) is
    /// not a live journal and stays `None`.
    pub hot_journal: Option<PathBuf>,
    /// Any of `chunks`, `chunk_fts`, `source_files` exists.
    pub has_index_tables: bool,
    /// The `metadata` table exists and holds a row.
    pub has_metadata_row: bool,
    /// `metadata.signature`, when there is a row.
    pub signature: Option<String>,
    /// Present when the index was written by this port.
    pub rust_metadata: Option<BTreeMap<String, String>>,
    /// The `sqlite_master.sql` of `chunk_fts`, when the table exists.
    ///
    /// The virtual-table statement is the only place FTS5 records its own
    /// options: [`has_contentless_delete`] reads it to tell a table that can
    /// delete a row by rowid (the opt-in incremental schema) from the default
    /// one, which cannot be updated per document.
    pub chunk_fts_sql: Option<String>,
    /// Every `sqlite_master` table.
    ///
    /// This is the evidence the build's ownership check reads: a file is a
    /// sag2 index only if every table is a sag2 table or SQLite's own
    /// bookkeeping (`sqlite_*`, which `ANALYZE` writes), its provenance proves
    /// sag2 origin, and the core tables have the columns this build reads (see
    /// [`CorpusIndex::open`](crate::CorpusIndex::open)).  Empty for a missing file and when
    /// a hot journal short-circuits [`inspect`]: the file is mid-write and cannot be read
    /// without writing, so ownership for such a file is proved on a recovered
    /// copy instead.
    pub tables: BTreeSet<String>,
}

/// Whether `name` is a table of the sag2 schema, or SQLite's own bookkeeping.
///
/// `chunk_fts` is an FTS5 table and brings its `chunk_fts_data`, `_idx`,
/// `_content`, `_docsize` and `_config` shadow tables.  SQLite reserves the
/// `sqlite_` prefix for itself — `CREATE TABLE sqlite_stat1 …` fails with
/// "object name reserved for internal use" — so a table with that prefix is
/// always SQLite's: `sqlite_sequence` (the rowid counter) and the `sqlite_stat*`
/// tables `ANALYZE`/`PRAGMA optimize` write.  A user table cannot hide behind
/// one, and an analyzed index stays this build's.
fn is_index_table(name: &str) -> bool {
    matches!(
        name,
        "metadata"
            | "chunks"
            | "chunk_fts"
            | "source_files"
            | "index_statistics"
            | "rust_index_metadata"
    ) || name.starts_with("chunk_fts_")
        || name.starts_with("sqlite_")
}

/// `chunks` columns for a materialised index (`build::build`).
const CHUNKS_MATERIALISED: [&str; 9] = [
    "id",
    "document_id",
    "title",
    "heading",
    "content",
    "full_doc",
    "spans",
    "characters",
    "source_id",
];

/// `chunks` columns for a `source_dir` index (`build::build`).
const CHUNKS_CONTENTLESS: [&str; 9] = [
    "id",
    "document_id",
    "title",
    "heading",
    "start_char",
    "end_char",
    "spans",
    "characters",
    "source_id",
];

/// The tables every sag2 index carries.
const CORE_TABLES: [&str; 4] = ["metadata", "chunks", "chunk_fts", "index_statistics"];

/// Whether `columns` is exactly `expected`, in order.
fn has_columns(columns: &[String], expected: &[&str]) -> bool {
    columns.len() == expected.len()
        && columns
            .iter()
            .zip(expected)
            .all(|(column, name)| column == name)
}

/// Whether `table` has the columns this build reads and writes for it.
///
/// Only the tables a build writes into are checked; the FTS5 shadow tables are
/// FTS5's own layout, and a missing `rust_index_metadata` is a Python-built
/// index this build may rebuild.
fn has_index_columns(table: &str, columns: &[String]) -> bool {
    match table {
        "metadata" => has_columns(columns, &["signature"]),
        "chunks" => {
            has_columns(columns, &CHUNKS_MATERIALISED) || has_columns(columns, &CHUNKS_CONTENTLESS)
        }
        "chunk_fts" => has_columns(columns, &["title", "heading", "body"]),
        "index_statistics" => has_columns(columns, &["signature", "data"]),
        "rust_index_metadata" => has_columns(columns, &["key", "value"]),
        "source_files" => has_columns(columns, &["document_id", "path", "sha256"]),
        _ => true,
    }
}

/// The columns of `table`, in declaration order.
fn table_columns(db: &Connection, table: &str) -> Result<Vec<String>, rusqlite::Error> {
    let mut statement = db.prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")?;
    let columns: Vec<String> = statement
        .query_map([table], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(columns)
}

/// Whether the persisted provenance proves `path` was built as a sag2 index.
///
/// Table names alone cannot: SQLite lets a user create a table called
/// `metadata`.  Two facts are proof, and either is enough:
///
/// * `metadata.signature` has the signature *shape* ([`signature`]'s array)
///   **and** the file has the four core tables.  Both this build and the
///   reference write the shape (`sag2.py:211-220`), so a Python-built index
///   proves origin this way; requiring the core tables too keeps an accidental
///   `metadata(signature)` table from passing as an index on an 18-byte array,
///   while a genuine index whose *columns* drifted still proves itself;
/// * `rust_index_metadata.format_version` exists — only this build writes that
///   key set.
///
/// The second is what keeps a real index repairable when a core table is
/// missing: a file that lost, say, `chunks` is not structurally an index any
/// more, so only this build's own `format_version` row proves it is ours.  The
/// `metadata` entry in [`CORE_TABLES`] needs no exception: a signature is read
/// from that table, so `signature.is_some()` already implies it exists.
fn proves_sag2(
    tables: &BTreeSet<String>,
    signature: Option<&str>,
    rust_metadata: Option<&BTreeMap<String, String>>,
) -> bool {
    let core_tables_present = CORE_TABLES.iter().all(|name| tables.contains(*name));
    (core_tables_present && signature.is_some_and(has_expected_format))
        || rust_metadata.is_some_and(|metadata| metadata.contains_key("format_version"))
}

/// What the ownership check concluded about an existing file.
pub(crate) enum Ownership {
    /// An empty database, or a sag2 index with the schema this build reads.
    Owned,
    /// A file this build does not own: a foreign database, or a hot file whose
    /// schema could not be recovered and verified (empty `tables`).  Writing
    /// there is refused.
    Foreign(Vec<String>),
    /// A proven sag2 index whose tables are not the schema this build reads: a
    /// column was renamed or dropped, or a core table is missing.  A rebuild
    /// recreates every table this build reads, so this is repairable — it is not
    /// someone else's data.
    Drift(Vec<String>),
}

/// The ownership verdict for an existing file.
///
/// A hot journal short-circuits [`inspect`]'s table list — the file is mid-write
/// and rolling the journal back is itself a write — so the verdict for such a
/// file is taken on a private copy (see [`recovered_ownership`]).
pub(crate) fn ownership(path: &Path, existing: &ExistingIndex) -> Result<Ownership, OpenError> {
    if existing.hot_journal.is_some() {
        return recovered_ownership(path);
    }
    ownership_of(
        path,
        &existing.tables,
        existing.signature.as_deref(),
        existing.rust_metadata.as_ref(),
    )
}

/// The ownership verdict for a table list, its provenance and its columns.
///
/// Ownership is proved **positively**, not by rejecting unknown names, and the
/// three answers are kept apart because the remedies differ:
///
/// 1. A table whose name is neither a sag2 table nor SQLite's own bookkeeping
///    (`sqlite_*`) means the file is a user database.  That is refused whatever
///    its content: writing there would add the sag2 tables inside it.
/// 2. A file made only of sag2 names but without proven origin is the
///    accidental shape (a user table called `metadata`, or four forged tables
///    with a signature that is not a signature).  It is refused, naming its own
///    tables as the evidence.  The signature *shape* counts as proof only on a
///    file that still has the core tables (a genuine index with drifted
///    columns); a missing core table needs this build's `format_version`.
/// 3. A file that proves origin but whose tables are not the schema this build
///    reads is **drift on a real index**: the schema changed under the index
///    (a renamed or dropped column, a missing core table), and a rebuild
///    repairs it.  [`CorpusIndex::open`] rebuilds instead of demanding
///    `IndexOptions::force`, which is for other people's databases.
///
/// A file with no tables at all is an empty SQLite database: there is nothing
/// to replace, so a build may use it.
fn ownership_of(
    path: &Path,
    tables: &BTreeSet<String>,
    signature: Option<&str>,
    rust_metadata: Option<&BTreeMap<String, String>>,
) -> Result<Ownership, OpenError> {
    if tables.is_empty() {
        return Ok(Ownership::Owned);
    }
    let foreign: Vec<String> = tables
        .iter()
        .filter(|name| !is_index_table(name))
        .cloned()
        .collect();
    if !foreign.is_empty() {
        return Ok(Ownership::Foreign(foreign));
    }
    if !proves_sag2(tables, signature, rust_metadata) {
        // Our names without our provenance.  When the core shape is complete
        // the missing proof is the `metadata` row itself; otherwise the file's
        // own tables are the evidence.
        let complete = CORE_TABLES.iter().all(|name| tables.contains(*name));
        return Ok(Ownership::Foreign(if complete {
            vec!["metadata".to_owned()]
        } else {
            tables.iter().cloned().collect()
        }));
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut drifted: Vec<String> = CORE_TABLES
        .iter()
        .filter(|name| !tables.contains(**name))
        .map(|name| (*name).to_owned())
        .collect();
    for table in tables {
        if !has_index_columns(table, &table_columns(&db, table)?) && !drifted.contains(table) {
            drifted.push(table.clone());
        }
    }
    if drifted.is_empty() {
        Ok(Ownership::Owned)
    } else {
        Ok(Ownership::Drift(drifted))
    }
}

/// The ownership verdict for a file whose journal is hot.
///
/// SQLite only plays a hot journal back on a write-capable open, and the
/// caller's file must not be written.  A copy of `<path>` and `<path>-journal`
/// is opened write-capable instead: playback recovers exactly the state the
/// rebuild would start from, and the original keeps its bytes whether the
/// answer is yes or no — a foreign database is refused byte-identical even with
/// a hot journal beside it.
///
/// The copy lives **beside the index**, in a sibling directory of `path` that
/// holds the copied index and its journal ([`create_verify_directory`]).  It is
/// on the index's own filesystem and needs what a rebuild there needs as well:
/// the index and journal bytes of free space, and write permission on the
/// parent directory.  The system temp directory is not used: it is usually
/// another filesystem — on Linux often a tmpfs sized in megabytes — and an
/// index is hundreds of megabytes at the declared load, so a copy there runs
/// out of room for a reason that has nothing to do with the index.  The
/// directory is removed on every exit path.
///
/// Every failure of making or opening the copy is [`OpenError::VerifyCopy`],
/// naming the location that failed and the OS error.  A verdict error that
/// [`ownership_of`] produces on the recovered copy is that error itself.
fn recovered_ownership(path: &Path) -> Result<Ownership, OpenError> {
    let directory = create_verify_directory(path)?;
    let copy = directory.path().join("index.sqlite");
    std::fs::copy(path, &copy).map_err(|error| verify_copy(&copy, error))?;
    let journal = sibling(&copy, "-journal");
    std::fs::copy(sibling(path, "-journal"), &journal)
        .map_err(|error| verify_copy(&journal, error))?;
    {
        let db = Connection::open(&copy)
            .map_err(|error| verify_copy(&copy, std::io::Error::other(error)))?;
        // A write-capable open plays the journal back before the first
        // statement; `BEGIN IMMEDIATE` asks for the write lock explicitly
        // instead of relying on which read touches the pager first.
        db.execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
            .map_err(|error| verify_copy(&copy, std::io::Error::other(error)))?;
    }
    let facts = read_index_facts(&copy)
        .map_err(|error| verify_copy(&copy, std::io::Error::other(error)))?;
    ownership_of(
        &copy,
        &facts.tables,
        facts.signature.as_deref(),
        facts.rust_metadata.as_ref(),
    )
}

/// The directory a hot-journal verification copy lives in: removed with its
/// contents when dropped, on every exit path.
///
/// The directory `.<file name>.sag2-index-verify-<pid>-<n>` beside the index
/// is removed when the verification ends or unwinds; a process killed hard
/// during it (`SIGKILL`, power loss) leaves it — it holds only a copy, and it
/// is safe to delete.
struct VerifyDirectory(PathBuf);

impl VerifyDirectory {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for VerifyDirectory {
    fn drop(&mut self) {
        // A failed removal must not mask the verdict or the error on its way out.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Create the [`VerifyDirectory`] beside `path`, named
/// `.<file name>.sag2-index-verify-<pid>-<n>` in the index's parent directory.
///
/// The name is a hidden directory named after the index and this process, so
/// it collides with neither an index nor its `<path>-journal` nor the copy of
/// another open.  A leftover of a crashed process that had the same id is
/// stepped over, never reused or removed.  What a process killed hard during
/// its verification leaves behind is such a leftover ([`VerifyDirectory`]): it
/// holds only a copy, and it is safe to delete.
fn create_verify_directory(path: &Path) -> Result<VerifyDirectory, OpenError> {
    loop {
        let mut name = std::ffi::OsString::from(".");
        name.push(path.file_name().unwrap_or_default());
        name.push(format!(
            ".sag2-index-verify-{}-{}",
            std::process::id(),
            RECOVERY_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let directory = path.with_file_name(name);
        match std::fs::create_dir(&directory) {
            Ok(()) => return Ok(VerifyDirectory(directory)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(OpenError::VerifyCopy {
                    path: directory,
                    source,
                });
            }
        }
    }
}

/// [`OpenError::VerifyCopy`] for `path`, the location a failed step of the
/// verification copy worked on.
fn verify_copy(path: &Path, source: std::io::Error) -> OpenError {
    OpenError::VerifyCopy {
        path: path.to_path_buf(),
        source,
    }
}

/// `<path><suffix>`: a file SQLite derives from the database filename, in the
/// same directory — the rollback journal (`-journal`) and the write-ahead
/// log (`-wal`).
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// The sibling `<path>-journal` when it is a live rollback journal.
///
/// Shared with the swap builder: a swap cannot rename a replacement over a
/// destination whose journal is hot, because the stale journal would describe
/// the old inode and the pair would read as mid-write (or be rolled back into
/// the replacement by a writable open).
pub(crate) fn hot_journal_beside(path: &Path) -> Option<PathBuf> {
    let journal = sibling(path, "-journal");
    is_hot_journal(&journal).then_some(journal)
}

/// Whether `journal` holds a transaction SQLite has not rolled back.
///
/// SQLite's own test reads **one** byte and calls the journal hot when it is
/// non-zero (`sqlite3.c:63254-63257`), so the eight-byte magic is only a
/// stronger check.  Classifying by the first byte keeps this a superset of
/// SQLite's test: a journal this build calls hot is always one SQLite would
/// also play back, which is what lets a torn header (1..7 bytes of a real
/// header, or a foreign file that overwrote it) reach the same rebuild or
/// `Strict` refusal as a full one instead of failing later with a raw
/// `SQLITE_READONLY_ROLLBACK`.
///
/// A zero-byte journal (the residue of a clean `TRUNCATE`-mode commit) and one
/// whose first byte is zero have no header to play back and are inert.  An
/// unreadable journal is treated as hot, as SQLite does when it cannot open
/// one (`sqlite3.c:63270-63278`); a missing one is simply absent.
fn is_hot_journal(journal: &Path) -> bool {
    match File::open(journal) {
        Ok(mut file) => {
            let mut first = [0_u8; 1];
            // A shorter-than-one-byte read leaves the byte zero.
            file.read_exact(&mut first).is_ok() && first[0] != 0
        }
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Refuse a write-ahead-log index before SQLite opens it (CVE-2026-119375).
///
/// SQLite [`SQLITE_VERSION`] — the version this build bundles and certifies —
/// reads a database through a sibling `<path>-wal` as soon as that file
/// exists, whatever the database header says, and a WAL whose page size
/// differs from the database's makes it return the unread tail of a page
/// buffer as page content.  The builder never writes such a pair
/// ([`build`](crate::build) sets `journal_mode=TRUNCATE`), and neither does
/// the reference, so an index that is, or sits beside, a write-ahead log came
/// from someone else.  Two conditions are refused, in this order:
///
/// 1. the database header declares WAL mode — byte 18 or byte 19 is 2 — first,
///    because when both hold the `-wal` beside the file may hold committed
///    transactions and the remedy is not to delete it;
/// 2. a `<path>-wal` exists, whatever the header says.
///
/// `mode` and `beside` build the caller's error for the two cases, so the
/// builder reports the same refusal as its own error without a conversion
/// that could fail.  Everything else is `Ok`: a path that is not a regular
/// file was refused by [`inspect`] before the decision table ran, so it is
/// never opened here; a file shorter than the 100-byte header or without the
/// SQLite magic (SQLite reports both as it always did), and a header the call
/// could not read (SQLite cannot open the file either).  At most 100 bytes are
/// read and the sibling is looked up with one
/// [`symlink_metadata`](std::fs::symlink_metadata) call; nothing is written.
pub(crate) fn refuse_wal<E>(
    path: &Path,
    beside: fn(PathBuf, PathBuf) -> E,
    mode: fn(PathBuf) -> E,
) -> Result<(), E> {
    // Before any open, as `retrieve::read_source` does: a FIFO with no writer
    // blocks in `open`.
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Ok(());
    }
    let mut header = [0_u8; 100];
    let complete = File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok();
    if !complete || header[..16] != *b"SQLite format 3\0" {
        return Ok(());
    }
    if header[18] == 2 || header[19] == 2 {
        return Err(mode(path.to_owned()));
    }
    let wal = sibling(path, "-wal");
    match std::fs::symlink_metadata(&wal) {
        // Whatever its type: SQLite opens any `-wal` that is there, so a
        // sibling of any type is refused, fail-closed — not left to what
        // SQLite makes of a directory or a dangling link of that name.
        Ok(_) => Err(beside(path.to_owned(), wal)),
        // Absent, or not to be found out (an unsearchable directory, a name
        // too long for the file to exist): SQLite cannot open the pair either.
        Err(_) => Ok(()),
    }
}

/// The message of [`OpenError::WalBeside`] and of
/// [`BuildError::WalBeside`](crate::BuildError::WalBeside).
pub(crate) fn wal_beside_message(path: &Path, wal: &Path) -> String {
    format!(
        "the index {} has a write-ahead log beside it ({}); refusing to open \
         it: SQLite {SQLITE_VERSION} can return uninitialized memory when a \
         `-wal` file's page size differs from the database's \
         (CVE-2026-119375). This build writes rollback-journal indexes and \
         never a `-wal` file; delete the `-wal` entry and open the index again",
        path.display(),
        wal.display()
    )
}

/// The message of [`OpenError::WalMode`] and of
/// [`BuildError::WalMode`](crate::BuildError::WalMode).
pub(crate) fn wal_mode_message(path: &Path) -> String {
    format!(
        "the index {} is in WAL mode; refusing to open it: SQLite \
         {SQLITE_VERSION} can return uninitialized memory when a `-wal` \
         file's page size differs from the database's (CVE-2026-119375). This \
         build writes rollback-journal indexes and never a WAL-mode one; \
         rebuild the index at another path, or delete this file and build \
         again",
        path.display()
    )
}

/// Refuse an existing path that is neither a regular file nor a directory,
/// before SQLite opens it: a FIFO with no writer blocks in `open`, and a
/// socket or device is no database.  The entry itself is read
/// ([`symlink_metadata`](std::fs::symlink_metadata)), so a symbolic link is
/// refused whatever it points at, and the check names what it saw rather than
/// following it.  An absent path, or one the metadata call cannot find (an
/// unsearchable directory, a parent that is not a directory), passes: the
/// caller's open reports it as it always did.  A directory passes too;
/// [`inspect`] names that condition itself.
pub(crate) fn refuse_non_regular<E>(path: &Path, refused: fn(PathBuf) -> E) -> Result<(), E> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            let kind = metadata.file_type();
            if kind.is_file() || kind.is_dir() {
                Ok(())
            } else {
                Err(refused(path.to_owned()))
            }
        }
        Err(_) => Ok(()),
    }
}

/// Read the open-relevant facts about `path` without writing anything.
///
/// This is the choke point every open of an index goes through first —
/// [`open`](crate::open), [`CorpusIndex::open`](crate::CorpusIndex::open),
/// [`open_readonly`](crate::open_readonly), [`open_recorded`](crate::open_recorded),
/// the ownership check, and the gate tool's own read-only connection — so it is
/// where a write-ahead-log file is refused: before SQLite opens it and before
/// a hot-journal verdict copies anything; and where a path that is not a
/// regular file is refused, because a FIFO would block in `open` and a socket
/// or device is no database.
pub fn inspect(path: &Path) -> Result<ExistingIndex, OpenError> {
    if path.is_dir() {
        return Err(OpenError::Directory(path.to_owned()));
    }
    refuse_non_regular(path, OpenError::NotARegularFile)?;
    if !path.exists() {
        return Ok(ExistingIndex::default());
    }
    refuse_wal(
        path,
        |path, wal| OpenError::WalBeside { path, wal },
        |path| OpenError::WalMode { path },
    )?;
    // A hot journal means SQLite left a transaction half-applied.  Reading it
    // needs a write-capable open (which rolls the journal back); a read-only
    // pager is refused with `SQLITE_READONLY`.  This function must not write,
    // so it reports the journal and lets the decision table rebuild or refuse.
    if let Some(journal) = hot_journal_beside(path) {
        return Ok(ExistingIndex {
            file_exists: true,
            hot_journal: Some(journal),
            ..ExistingIndex::default()
        });
    }
    Ok(read_index_facts(path)?)
}

/// The facts of a file whose journal is not hot.
///
/// Split from [`inspect`] so the ownership check can read a *recovered copy*
/// directly: on a copy SQLite has already played the journal back, and asking
/// [`is_hot_journal`] again would re-classify a torn header the same way and
/// hide the table list the check needs.  The error is SQLite's own, so the
/// ownership check can name the copy it came from.
fn read_index_facts(path: &Path) -> Result<ExistingIndex, rusqlite::Error> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // The same five-second wait every pool reader installs
    // (`pool.rs::Reader::open`): a rebuild's commit lock must not turn a valid,
    // unchanged index into an immediate `SQLITE_BUSY`, which `inspect` callers
    // (the generation pin included) would otherwise read as a changed file.
    // It goes on before the first statement, because the read-only open itself
    // can race a rebuild.
    db.busy_timeout(Duration::from_secs(5))?;
    let tables: BTreeSet<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type='table'")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;

    let has_index_tables = ["chunks", "chunk_fts", "source_files"]
        .iter()
        .any(|name| tables.contains(*name));
    let has_metadata_row = if tables.contains("metadata") {
        db.query_row("SELECT EXISTS(SELECT 1 FROM metadata)", [], |row| {
            row.get::<_, bool>(0)
        })?
    } else {
        false
    };
    // A drifted table may be missing the column read below.  That is a fact
    // about the file — the provenance is unknown and the ownership check names
    // the table — not a read failure to turn into a bare SQL error.
    let signature: Option<String> = if has_metadata_row
        && table_columns(&db, "metadata")?
            .iter()
            .any(|column| column == "signature")
    {
        db.query_row("SELECT signature FROM metadata LIMIT 1", [], |row| {
            row.get(0)
        })
        .optional()?
    } else {
        None
    };
    let rust_metadata = if tables.contains("rust_index_metadata")
        && has_columns(
            &table_columns(&db, "rust_index_metadata")?,
            &["key", "value"],
        ) {
        Some(rust_metadata_rows(&db)?)
    } else {
        None
    };
    let chunk_fts_sql = if tables.contains("chunk_fts") {
        db.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='chunk_fts'",
            [],
            |row| row.get(0),
        )
        .optional()?
    } else {
        None
    };
    Ok(ExistingIndex {
        file_exists: true,
        hot_journal: None,
        has_index_tables,
        has_metadata_row,
        signature,
        rust_metadata,
        chunk_fts_sql,
        tables,
    })
}

/// Every `rust_index_metadata` key/value row.
pub(super) fn rust_metadata_rows(
    db: &Connection,
) -> Result<BTreeMap<String, String>, rusqlite::Error> {
    let mut entries = BTreeMap::new();
    let mut statement = db.prepare("SELECT key, value FROM rust_index_metadata")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        entries.insert(row.get::<_, String>(0)?, row.get::<_, String>(1)?);
    }
    Ok(entries)
}

/// Whether an FTS5 statement enables deleting a row by rowid.
///
/// `contentless_delete=1` is what makes the opt-in incremental layout
/// updatable: the update deletes a changed or vanished document's FTS rows by
/// their `chunks.id` rowid.  The comparison drops whitespace so the statement
/// this build writes and a hand-written `contentless_delete = 1` are the same
/// option, not two spellings of the schema.
pub(crate) fn has_contentless_delete(statement: &str) -> bool {
    statement
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect::<String>()
        .contains("contentless_delete=1")
}

/// Which `chunks` row layout the file carries (`sag2.py:236-252`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunksLayout {
    /// `content`/`full_doc`: the row carries its text.
    Materialised,
    /// `start_char`/`end_char`: the text is rebuilt from the source tree.
    Contentless,
}

/// Whether `chunks` is the materialised or the contentless layout, and the
/// [`OpenError::SourceDirRequired`] that lets a reader pick the right one.
pub(crate) fn chunks_layout(db: &Connection) -> Result<ChunksLayout, OpenError> {
    let columns = table_columns(db, "chunks")?;
    if has_columns(&columns, &CHUNKS_MATERIALISED) {
        Ok(ChunksLayout::Materialised)
    } else if has_columns(&columns, &CHUNKS_CONTENTLESS) {
        Ok(ChunksLayout::Contentless)
    } else {
        Err(OpenError::SchemaDrift {
            tables: vec!["chunks".to_owned()],
        })
    }
}
