//! Index construction: the `CorpusIndex.__init__` build branch
//! (`sag2.py:197-311`) and `_load_statistics` (`sag2.py:328-401`).
//!
//! The schema, the signature, the `chunks` row layout and the cached
//! statistics JSON are the Python ones (design §3.1 scheme A); only the
//! provenance keys live in the extra `rust_index_metadata` table (design
//! §3.2).  Row order is insertion order: `document_id` is the corpus position
//! plus one, duplicates (by `title + "\n" + text`) keep their gap, and chunk
//! ids are the global insertion counter.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Transaction};
use sag2_core::{
    chunk_document_with, diversity_tokens, tokenize_with_segmenter, utf16_length, AnalysisError,
    ChunkError, ChunkProfile, DictionaryAnalysis, Profile,
};
use sag2_json::{compact_json, Object, Value};
use sha2::{Digest, Sha256};

use crate::open::{
    check_versions, chunks_layout, hot_journal_beside, inspect, ownership, refuse_wal,
    wal_beside_message, wal_mode_message, ChunksLayout, IndexOptions, OpenError, Ownership,
    RuntimeVersions,
};
use crate::signature::signature_with;
use crate::statistics::Statistics;

/// The corpus row's `idx` value, distinguishing a missing key from JSON null.
///
/// `sag2.py:187` renders `str(doc.get("idx", position))`, and the two shapes
/// have different results: a **missing** key falls back to the row position
/// (`"0"`, `"1"`, …) while a present `null` becomes `str(None)` = `"None"`.
/// A serde `Option` collapses both into `None`, so the loaders keep the
/// distinction here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DocumentIdx<'a> {
    /// The row has no `idx` key: the corpus position is rendered.
    #[default]
    Absent,
    /// The row has `"idx": null`: `str(None)` is the literal `"None"`.
    Null,
    /// The row has a string `idx`, used verbatim (before the `"_"` split).
    Text(&'a str),
}

/// `sag2.py:182`'s default path for a row that names no file.
///
/// The statistics pass resolves the same `None` to `"document.md"`
/// (`chunking.py:67`), so only a pathless row chunks twice (design §9 R13).
/// Exposed because the insert chunking is observable through `source_files`
/// and because the diversity-subset test must drive the same second pass
/// without copying the literal.
pub const INSERT_CHUNK_PATH: &str = "document.txt";

/// One corpus row (`sag2.py:182-187`, design §2.5).
///
/// `path` is the **raw** row path.  The index build resolves `None` to
/// [`INSERT_CHUNK_PATH`], while `chunk_document` resolves its own
/// `None` to `"document.md"` (`chunking.py:67`); the two defaults are
/// deliberately not unified (design §9 R13).
#[derive(Debug, Clone, Copy)]
pub struct Document<'a> {
    /// The document title.
    pub title: &'a str,
    /// The document text.
    pub text: &'a str,
    /// The raw row path; `None` becomes [`INSERT_CHUNK_PATH`] at build time.
    ///
    /// An empty value is the reference's present null and present `""`: both
    /// are falsy for `chunking.py:67`, so they chunk as `document.md` and do
    /// **not** take the insert default.
    pub path: Option<&'a str>,
    /// `sag2.py:187`: `source_id` is `str(doc.get("idx", position)).rsplit("_", 1)[0]`.
    pub idx: DocumentIdx<'a>,
}

/// The `source_dir` build requires the corpus row to name its file.
#[derive(Debug)]
pub enum BuildError {
    /// SQLite rejected a statement or the file.
    Sqlite(crate::SqliteError),
    /// A corpus source file could not be read.
    Io {
        /// The file that failed.
        path: PathBuf,
        /// The underlying I/O error.
        error: std::io::Error,
    },
    /// A corpus source file is not valid UTF-8.
    NotUtf8 {
        /// The file that failed.
        path: PathBuf,
    },
    /// `source_dir` is set but the corpus row has no `path`.
    MissingPath {
        /// The corpus row position.
        position: usize,
    },
    /// The corpus row has an empty title or text.
    EmptyDocument {
        /// The corpus row position.
        position: usize,
    },
    /// The analysis pipeline failed while tokenising (a dictionary profile
    /// whose dictionary could not be read at segmentation time).
    Analysis(AnalysisError),
    /// Chunking refused the configured target (`chunking.py:66`).
    Chunk(ChunkError),
    /// The build target is, or sits beside, a write-ahead log: refused before
    /// SQLite opens it, with the message of
    /// [`OpenError::WalBeside`](crate::OpenError::WalBeside).
    WalBeside {
        /// The refused target.
        path: PathBuf,
        /// The `<path>-wal` beside it.
        wal: PathBuf,
    },
    /// The build target's header declares WAL mode: refused before SQLite
    /// opens it, with the message of
    /// [`OpenError::WalMode`](crate::OpenError::WalMode).
    WalMode {
        /// The refused target.
        path: PathBuf,
    },
    /// The caller's [`BuildHandle`] cancelled the build at a checkpoint, so
    /// the transaction rolled back and the target keeps its previous contents.
    Cancelled,
    /// A [`build_swap`] completion failed while installing the built artifact
    /// over its destination; the destination keeps its previous contents.
    Swap {
        /// The destination the build could not replace.
        path: PathBuf,
        /// The underlying I/O error (`rename(2)`, or a target that is not a
        /// file name).
        error: std::io::Error,
    },
    /// [`IndexOptions::incremental`](crate::IndexOptions::incremental) was set
    /// without a `source_dir`.
    ///
    /// The incremental schema needs the contentless layout: its per-document
    /// delete works on `source_files.path` and rebuilds chunk text from the
    /// tree.  A materialised build stores its text and has no path map.
    IncrementalNeedsSourceDir,
    /// The target is not an opt-in incremental index, so it cannot be updated
    /// in place.
    ///
    /// Its `chunks` table is not the contentless layout, or its `chunk_fts`
    /// table was created without `contentless_delete=1`, or it has no
    /// `source_files` path map.  Build it with
    /// [`IndexOptions::incremental`](crate::IndexOptions::incremental) (and a
    /// `source_dir`) first; a rebuild is the only way to change the layout.
    NotIncremental,
    /// An update was asked for with options the index was not built with.
    ///
    /// `field` is the [`changed_field`](crate::changed_field) name of the
    /// signature component that differs; `stored` and `requested` are that
    /// component's values, so the caller can repeat the build's option.
    SignatureMismatch {
        /// The signature component that differs.
        field: &'static str,
        /// The value in the index.
        stored: String,
        /// The value the update would produce.
        requested: String,
    },
    /// The existing index could not be inspected, is foreign, or records
    /// another runtime.
    ///
    /// This wraps the open-side vocabulary ([`OpenError`](crate::OpenError)):
    /// a missing file, a hot journal, a foreign database, a drifted schema or
    /// an incompatible version key.
    Index(Box<crate::OpenError>),
    /// An FTS5 shadow table does not decode as this build's SQLite wrote it.
    ///
    /// [`update_from_directory`] reads `chunk_fts_docsize` to recompute the
    /// BM25 averages; a blob that is not one varint per column means the index
    /// is corrupt, so the update is refused rather than writing another
    /// averages record over it.
    CorruptFts {
        /// The shadow table that failed.
        table: &'static str,
    },
}
impl std::fmt::Display for BuildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::Sqlite(error) => write!(formatter, "{error}"),
            BuildError::Io { path, error } => {
                write!(formatter, "cannot read {}: {error}", path.display())
            }
            BuildError::NotUtf8 { path } => {
                write!(formatter, "{} is not valid UTF-8", path.display())
            }
            BuildError::MissingPath { position } => write!(
                formatter,
                "corpus row {position} needs a path when source_dir is set"
            ),
            BuildError::EmptyDocument { position } => write!(
                formatter,
                "corpus row {position} needs non-empty title and text"
            ),
            BuildError::Analysis(error) => write!(formatter, "{error}"),
            BuildError::Chunk(error) => write!(formatter, "{error}"),
            BuildError::WalBeside { path, wal } => {
                write!(formatter, "{}", wal_beside_message(path, wal))
            }
            BuildError::WalMode { path } => {
                write!(formatter, "{}", wal_mode_message(path))
            }
            BuildError::Cancelled => write!(formatter, "build cancelled"),
            BuildError::Swap { path, error } => {
                write!(formatter, "cannot swap {}: {error}", path.display())
            }
            BuildError::IncrementalNeedsSourceDir => write!(
                formatter,
                "the incremental schema needs a source_dir (contentless) build"
            ),
            BuildError::NotIncremental => write!(
                formatter,
                "the index is not an opt-in incremental index (contentless_delete=1 \
                 with a source_files path map); build it with the incremental option \
                 first, because changing the layout needs a rebuild"
            ),
            BuildError::SignatureMismatch {
                field,
                stored,
                requested,
            } => write!(
                formatter,
                "the index was built with another {field}: it records {stored}, the \
                 update would write {requested}; repeat the build's option"
            ),
            BuildError::Index(error) => write!(formatter, "{error}"),
            BuildError::CorruptFts { table } => {
                write!(formatter, "the FTS5 shadow table {table} is corrupt")
            }
        }
    }
}

impl std::error::Error for BuildError {}

impl From<rusqlite::Error> for BuildError {
    fn from(error: rusqlite::Error) -> Self {
        BuildError::Sqlite(error.into())
    }
}

impl From<AnalysisError> for BuildError {
    fn from(error: AnalysisError) -> Self {
        BuildError::Analysis(error)
    }
}

impl From<OpenError> for BuildError {
    fn from(error: OpenError) -> Self {
        BuildError::Index(Box::new(error))
    }
}

/// One monotonic checkpoint a [`build_with`] run reports to its control
/// surface.
///
/// `documents_done` counts the corpus rows whose pass through the batch loop
/// finished (skipped duplicates included), `documents_total` is the corpus
/// size and `chunks_done` is the number of `chunks` rows inserted so far.  A
/// later event never reports a smaller stage, `documents_done` or
/// `chunks_done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildProgress {
    /// The phase the checkpoint belongs to.
    pub stage: BuildStage,
    /// Corpus rows processed so far.
    pub documents_done: usize,
    /// Corpus rows in this build.
    pub documents_total: usize,
    /// Chunk rows inserted so far.
    pub chunks_done: usize,
}

/// A monotonic phase of a [`build_with`] run.
///
/// The variants are ordered: `Preparing < Inserting < Committing < Committed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BuildStage {
    /// Reading and chunking; the first batch has not been inserted yet.
    Preparing,
    /// Inserting prepared documents into `chunks` and `chunk_fts`.
    Inserting,
    /// Writing the document index, the FTS `optimize` and the statistics rows.
    Committing,
    /// The transaction committed; this is the last event.
    Committed,
}

/// One input file a tolerant build or corpus load could not read or decode.
///
/// [`build_tolerant`] and the CLI's `--skip-invalid` directory load record
/// these and keep going instead of failing the whole batch; the fail-fast
/// [`build`] returns the same failure as a [`BuildError`] instead.  `path` is
/// the corpus row's path — relative to the source directory, the value
/// `source_files.path` would carry if the row were indexed — and `reason` says
/// why it was skipped.
#[derive(Debug)]
pub struct BuildIssue {
    /// The corpus row's path, relative to the source directory.
    pub path: PathBuf,
    /// Why the file was skipped.
    pub reason: BuildIssueReason,
}

impl std::fmt::Display for BuildIssue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.path.display(), self.reason)
    }
}

/// Why a tolerant build or corpus load skipped one input.
#[derive(Debug)]
#[non_exhaustive]
pub enum BuildIssueReason {
    /// The file could not be read.
    Unreadable(std::io::Error),
    /// The file's bytes are not valid UTF-8.
    NotUtf8,
}

impl std::fmt::Display for BuildIssueReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildIssueReason::Unreadable(error) => write!(formatter, "cannot read: {error}"),
            BuildIssueReason::NotUtf8 => write!(formatter, "not valid UTF-8"),
        }
    }
}

impl BuildIssueReason {
    /// The whole-build failure this reason becomes when isolation is off.
    fn into_build_error(self, path: PathBuf) -> BuildError {
        match self {
            BuildIssueReason::Unreadable(error) => BuildError::Io { path, error },
            BuildIssueReason::NotUtf8 => BuildError::NotUtf8 { path },
        }
    }
}

/// The outcome of a tolerant build.
///
/// `statistics` is the value the fail-fast [`build`] returns for the same
/// committed rows; `issues` lists the `source_dir` inputs the build skipped,
/// sorted by path.  A materialised build, or one whose every input was
/// readable, returns an empty list.
#[derive(Debug)]
pub struct BuildReport {
    /// The statistics written to `index_statistics`.
    pub statistics: Statistics,
    /// Skipped inputs, sorted by path.
    pub issues: Vec<BuildIssue>,
}

/// The optional progress and control surface of [`build_with`].
pub struct BuildControl<'a> {
    /// The caller's pause/cancel handle, or `None` for an uncontrolled build.
    pub handle: Option<&'a BuildHandle>,
    /// Receives each monotonic [`BuildProgress`] checkpoint.
    pub progress: &'a mut dyn FnMut(BuildProgress),
}

impl BuildControl<'_> {
    /// The checkpoint the batch loop and the commit path share.
    fn checkpoint(&self) -> bool {
        self.handle.is_none_or(BuildHandle::checkpoint)
    }
}

/// A caller-owned pause and cancel handle for [`build_with`].
///
/// The build checks it before the first row, between prepare batches and
/// immediately before the commit.  While paused it blocks at the next
/// checkpoint until [`resume`](Self::resume) or [`cancel`](Self::cancel); a
/// cancelled build drops its transaction, so the target keeps its previous
/// contents.  The handle is shared by reference and may be signalled from
/// another thread while the build runs.
#[derive(Debug, Default)]
pub struct BuildHandle {
    state: Mutex<BuildState>,
    resumed: Condvar,
}

#[derive(Debug, Default)]
struct BuildState {
    paused: bool,
    cancelled: bool,
}

impl BuildHandle {
    /// A handle that starts running.
    pub fn new() -> Self {
        Self::default()
    }

    /// Pause the build at its next checkpoint.
    pub fn pause(&self) {
        self.lock().paused = true;
    }

    /// Release a paused build.  A no-op when it is not paused.
    pub fn resume(&self) {
        self.lock().paused = false;
        self.resumed.notify_all();
    }

    /// Cancel the build; a paused one wakes and returns
    /// [`BuildError::Cancelled`].
    pub fn cancel(&self) {
        self.lock().cancelled = true;
        self.resumed.notify_all();
    }

    /// Whether [`cancel`](Self::cancel) has been called.
    pub fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BuildState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Block while paused, then report whether the build may continue.
    fn checkpoint(&self) -> bool {
        let mut state = self.lock();
        while state.paused && !state.cancelled {
            state = self
                .resumed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        !state.cancelled
    }
}

/// Build (or rebuild) the index at `path` from `corpus` (`sag2.py:197-311`).
///
/// `dictionary` is the segmenter resolved for
/// [`IndexOptions::profile`](crate::IndexOptions): every tokenised column and
/// the cached statistics use it, and its fingerprint is stored as
/// `rust_index_metadata.analysis_dict` (`"none"` for dictionary-free profiles).
///
/// Returns the [`Statistics`] the `index_statistics` row was written from, so
/// a caller that just built the index does not have to parse the JSON row back
/// (P-8).  The returned value is identical to
/// [`crate::statistics::load`] on the committed row.
///
/// This is [`build_with`] with an uncontrolled [`BuildControl`].
pub fn build(
    path: &Path,
    corpus: &[Document<'_>],
    fingerprint: &str,
    options: &IndexOptions,
    versions: &RuntimeVersions,
    dictionary: Option<&DictionaryAnalysis>,
) -> Result<Statistics, BuildError> {
    build_with(
        path,
        corpus,
        fingerprint,
        options,
        versions,
        dictionary,
        BuildControl {
            handle: None,
            progress: &mut |_: BuildProgress| {},
        },
    )
}

/// [`build`] with progress events, pause/resume and cancellation.
///
/// The control handle is checked before the first row, between prepare batches
/// and immediately before the transaction commits.  A cancelled build returns
/// [`BuildError::Cancelled`] with the transaction rolled back, so a rebuild
/// leaves the previous artifact intact.  Progress events are monotonic in
/// [`BuildStage`] and in their counts.
///
/// For a `source_dir` corpus, [`build_tolerant_with`] is the opt-in variant
/// that returns the inputs it skipped instead of failing on the first one.
pub fn build_with(
    path: &Path,
    corpus: &[Document<'_>],
    fingerprint: &str,
    options: &IndexOptions,
    versions: &RuntimeVersions,
    dictionary: Option<&DictionaryAnalysis>,
    control: BuildControl<'_>,
) -> Result<Statistics, BuildError> {
    build_inner(
        path,
        corpus,
        fingerprint,
        options,
        versions,
        dictionary,
        control,
        false,
    )
    .map(|report| report.statistics)
}

/// [`build`] with per-file failure isolation for a `source_dir` corpus.
///
/// A row whose file cannot be read or decoded as UTF-8 is recorded in the
/// returned [`BuildReport::issues`] and left out of the index instead of
/// aborting the build; every other row is indexed as usual.  The skipped row
/// keeps its corpus position, so `document_id` for the later rows keeps the
/// gap `position + 1` (exactly as a duplicate does) and the skipped row writes
/// neither a `chunks` row nor a `source_files` row, nor any statistics input.
///
/// The mode is opt-in and only affects the `source_dir` read: a materialised
/// build reads nothing, and a corpus-shape failure
/// ([`BuildError::MissingPath`], [`BuildError::EmptyDocument`]), a chunking or
/// analysis failure and a cancellation still fail the whole build.  The caller
/// owns the fingerprint, so it must make a skipped input change the fingerprint
/// when it is repaired or removed; otherwise the reused artifact keeps the
/// previous rows.  The CLI's directory fingerprint records each skipped path
/// for exactly this reason.
///
/// This is [`build_tolerant_with`] with an uncontrolled [`BuildControl`].
pub fn build_tolerant(
    path: &Path,
    corpus: &[Document<'_>],
    fingerprint: &str,
    options: &IndexOptions,
    versions: &RuntimeVersions,
    dictionary: Option<&DictionaryAnalysis>,
) -> Result<BuildReport, BuildError> {
    build_tolerant_with(
        path,
        corpus,
        fingerprint,
        options,
        versions,
        dictionary,
        BuildControl {
            handle: None,
            progress: &mut |_: BuildProgress| {},
        },
    )
}

/// [`build_tolerant`] with progress events, pause/resume and cancellation.
///
/// The control surface is the one of [`build_with`]: skipped rows are not in
/// `documents_total`, the remaining rows report progress as usual, and a
/// cancelled build drops the transaction exactly as the fail-fast path does.
pub fn build_tolerant_with(
    path: &Path,
    corpus: &[Document<'_>],
    fingerprint: &str,
    options: &IndexOptions,
    versions: &RuntimeVersions,
    dictionary: Option<&DictionaryAnalysis>,
    control: BuildControl<'_>,
) -> Result<BuildReport, BuildError> {
    build_inner(
        path,
        corpus,
        fingerprint,
        options,
        versions,
        dictionary,
        control,
        true,
    )
}

/// The shared build body; `tolerate` turns an unreadable `source_dir` input
/// into a [`BuildIssue`] instead of a [`BuildError`].
fn build_inner(
    path: &Path,
    corpus: &[Document<'_>],
    fingerprint: &str,
    options: &IndexOptions,
    versions: &RuntimeVersions,
    dictionary: Option<&DictionaryAnalysis>,
    control: BuildControl<'_>,
    tolerate: bool,
) -> Result<BuildReport, BuildError> {
    if !control.checkpoint() {
        return Err(BuildError::Cancelled);
    }
    // Before the parent directory is made and before SQLite opens the target
    // (CVE-2026-119375); see `open::refuse_wal`.
    refuse_wal(
        path,
        |path, wal| BuildError::WalBeside { path, wal },
        |path| BuildError::WalMode { path },
    )?;
    let contentless = options.source_dir.is_some();
    if options.incremental && !contentless {
        return Err(BuildError::IncrementalNeedsSourceDir);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|error| BuildError::Io {
                path: parent.to_owned(),
                error,
            })?;
        }
    }
    let expected = signature_with(
        fingerprint,
        options.chunk_chars,
        options.source_dir.as_deref(),
        options.chunk_profile,
    );
    let mut db = Connection::open(path)?;
    // A concurrent writer in rollback-journal mode holds `RESERVED`/`EXCLUSIVE`
    // for the length of its transaction, and SQLite's default is to fail the
    // colliding statement immediately with `SQLITE_BUSY`.  Wait up to five
    // seconds instead (the reference sets the same timeout on its main
    // connection, `W/core/src/store.rs:441`); past that the raw error still
    // reaches the caller through `BuildError::Sqlite`.
    db.busy_timeout(Duration::from_secs(5))?;
    // Build-only pragmas (P-4): this connection writes one covering
    // transaction and is then dropped.  `journal_mode=TRUNCATE` makes that
    // transaction recoverable: the rollback pre-images live in the journal file
    // (truncated at commit, not deleted), so a process crash or power loss
    // leaves the pair mid-write — recoverable, not consistent on disk.  The
    // roll-back itself happens on the next **write-capable** open, and only
    // this builder makes one: every other open this workspace performs
    // (`inspect`, `CorpusIndex::open`'s read path, `verify`, the query pool) is
    // `SQLITE_OPEN_READ_ONLY`, and SQLite refuses hot-journal play-back on a
    // read-only pager.  `inspect` therefore classifies the journal from its
    // header without writing (a sibling `<index>-journal` whose first byte is
    // non-zero, SQLite's own one-byte test), the §3.4 decision table turns
    // that into a rebuild under a rebuild policy or a dedicated refusal under
    // `Strict`, and a rebuild reopens writable, which lets SQLite roll the
    // journal back before the new transaction starts.  A MEMORY journal would
    // drop those on-disk pre-images entirely and could leave the artifact
    // corrupt instead.  `temp_store=MEMORY`
    // only buys bulk-load speed and measured neutral in peak RSS (±0.04 MiB).
    // `journal_mode` is connection state, not a persistent file property
    // (unlike WAL), and no gate compares page layout or journal mode.  A clean
    // build therefore leaves a zero-byte `<index>-journal` beside the artifact;
    // it has no header and is not a hot journal, so it is inert.
    //
    // No `cache_size` pragma, on purpose.  Measured twice: 2026-11-19 at 2000
    // documents (20 MB artifact — the `-65536` KiB page cache cost +9.69 MiB
    // peak RSS and interleaved samples put dropping it 3.6 ms *faster*), and
    // 2026-11-20 at 8000 documents (`docs=8000,words=400,seed=7`, a 69.6 MiB
    // artifact — past the 64 MiB point where a bigger cache could still pay).
    // At this size the cache fills completely instead of half-filling and
    // still loses: 36 interleaved processes / 72 measured builds put `-65536`
    // 57.7 ms ± 19.3 (1 SE) faster than SQLite's default while costing
    // +64.5 MiB peak RSS (116,176 → 182,194 KiB, i.e. 113.5 → 177.9 MiB),
    // and `-16384` was inside the noise band (−28.1 ms ± 19.3) for +14.6 MiB.
    // Under half a percent of a one-off build is not worth tens of MiB of
    // peak at either size measured, so SQLite's default cache (~2 MiB) stays.
    db.execute_batch("PRAGMA journal_mode=TRUNCATE; PRAGMA temp_store=MEMORY;")?;
    // `metadata` is created before the transaction, as it always was: creating it
    // inside would merge two write transactions into one and change the
    // artifact's header counters, so a fresh build would no longer be
    // byte-identical to earlier releases.  Only a drifted `metadata` — an index
    // whose `signature` column was renamed or dropped — is recreated first, so
    // the insert below can run.
    if metadata_needs_recreating(&db)? {
        db.execute_batch("DROP TABLE metadata")?;
    }
    db.execute_batch("CREATE TABLE IF NOT EXISTS metadata (signature TEXT NOT NULL)")?;
    let tx = db.transaction()?;
    if contentless {
        // The `content=''` FTS table and `source_files` replace the
        // materialised `content`/`full_doc` columns (`sag2.py:243-252`).  The
        // opt-in incremental layout differs in exactly one token:
        // `contentless_delete=1` lets a row's FTS entry be deleted by rowid,
        // which the per-document update needs.  The statement order (chunks,
        // chunk_fts, source_files) is what keeps a default build's artifact
        // bytes identical to earlier releases, so it is preserved here; only
        // the FTS statement text changes, and only when the flag is set.
        let fts_statement = if options.incremental {
            "CREATE VIRTUAL TABLE chunk_fts USING fts5(title,heading,body,content='',contentless_delete=1);"
        } else {
            "CREATE VIRTUAL TABLE chunk_fts USING fts5(title,heading,body,content='');"
        };
        tx.execute_batch(&format!(
            "DROP TABLE IF EXISTS chunks;
             DROP TABLE IF EXISTS chunk_fts;
             DROP TABLE IF EXISTS source_files;
             CREATE TABLE chunks (id INTEGER PRIMARY KEY, document_id INTEGER NOT NULL, \
             title TEXT NOT NULL, heading TEXT NOT NULL, \
             start_char INTEGER NOT NULL, end_char INTEGER NOT NULL, \
             spans TEXT NOT NULL, characters INTEGER NOT NULL, source_id TEXT NOT NULL);
             {fts_statement}
             CREATE TABLE source_files (document_id INTEGER PRIMARY KEY, path TEXT NOT NULL, sha256 TEXT NOT NULL);"
        ))?;
    } else {
        tx.execute_batch(
            "DROP TABLE IF EXISTS chunks;
             DROP TABLE IF EXISTS chunk_fts;
             DROP TABLE IF EXISTS source_files;
             CREATE TABLE chunks (id INTEGER PRIMARY KEY, document_id INTEGER NOT NULL, \
             title TEXT NOT NULL, heading TEXT NOT NULL, \
             content TEXT NOT NULL, full_doc TEXT NOT NULL, \
             spans TEXT NOT NULL, characters INTEGER NOT NULL, source_id TEXT NOT NULL);
             CREATE VIRTUAL TABLE chunk_fts USING fts5(title,heading,body);",
        )?;
    }

    let mut chunk_statement = tx.prepare("INSERT INTO chunks VALUES(?,?,?,?,?,?,?,?,?)")?;
    let mut fts_statement =
        tx.prepare("INSERT INTO chunk_fts(rowid,title,heading,body) VALUES(?,?,?,?)")?;
    let mut source_statement = if contentless {
        Some(tx.prepare("INSERT INTO source_files VALUES(?,?,?)")?)
    } else {
        None
    };

    // Duplicate detection is keyed by the first 16 bytes of the SHA-256 of a
    // document's `full_doc` — the stripped title, a newline, the text, the
    // bytes `prepare_row` inserts — so the set holds 16 bytes per corpus
    // document instead of a copy of every `full_doc`.  Two documents are
    // therefore duplicates exactly when their `full_doc` bytes are equal,
    // unless two of them collide on 128 bits; a 64-bit key was rejected for
    // collision risk.
    let mut seen: HashSet<[u8; 16]> = HashSet::new();
    let mut rows: Vec<CorpusRow> = Vec::new();
    // Empty unless `tolerate` and a `source_dir` read fails; sorted by path
    // before it is returned so the report is deterministic.
    let mut issues: Vec<BuildIssue> = Vec::new();
    for (position, document) in corpus.iter().enumerate() {
        let title = py_strip(document.title);
        // A materialised build chunks the caller's text and borrows it; a
        // contentless one chunks what it reads from `source_dir` and owns it.
        let (text, source_sha256, source_path) = match options.source_dir.as_deref() {
            None => (Cow::Borrowed(document.text), None, None),
            Some(source_dir) => {
                let relative = document.path.ok_or(BuildError::MissingPath { position })?;
                let file = source_dir.join(relative);
                match read_source_file(&file) {
                    Ok((text, digest)) => (Cow::Owned(text), Some(digest), Some(relative)),
                    // Opt-in isolation (B5): record the input and keep the
                    // other files.  The row keeps its position, so later rows
                    // keep the same `document_id` and the artifact is a
                    // deterministic partial corpus.
                    Err(reason) if tolerate => {
                        issues.push(BuildIssue {
                            path: PathBuf::from(relative),
                            reason,
                        });
                        continue;
                    }
                    Err(reason) => return Err(reason.into_build_error(file)),
                }
            }
        };
        if title.is_empty() || py_strip(&text).is_empty() {
            return Err(BuildError::EmptyDocument { position });
        }
        let duplicate = !seen.insert(full_doc_digest(title, &text));
        // A contentless index caches statistics over the deduplicated corpus
        // (`sag2.py:284-290`, `356-367`); a materialised one caches them over
        // the original corpus, duplicates included (`sag2.py:328-401`).
        let statistics_title = if contentless { title } else { document.title };
        if contentless {
            if duplicate {
                continue;
            }
            // `source_files` and `_load_statistics` both iterate the
            // deduplicated corpus (`sag2.py:284-290`, `356-367`).
            source_statement
                .as_mut()
                .ok_or(BuildError::MissingPath { position })?
                .execute(rusqlite::params![
                    (position + 1) as i64,
                    source_path.ok_or(BuildError::MissingPath { position })?,
                    source_sha256
                ])?;
        } else if duplicate {
            // The duplicate inserts nothing; it only joins the statistics.
            rows.push(CorpusRow {
                position,
                statistics_title,
                text,
                path: document.path,
                insert: None,
            });
            continue;
        }

        // `sag2.py:187`: `str(doc.get("idx", position)).rsplit("_", 1)[0]`.  A
        // present null is `str(None)` = "None", which is not the position
        // fallback; neither that nor a position contains `_`, so only a
        // textual `idx` is cut.
        let source_id: Cow<'_, str> = match document.idx {
            DocumentIdx::Absent => Cow::Owned(position.to_string()),
            DocumentIdx::Null => Cow::Borrowed("None"),
            DocumentIdx::Text(idx) => match idx.rsplit_once('_') {
                Some((left, _)) => Cow::Borrowed(left),
                None => Cow::Borrowed(idx),
            },
        };
        rows.push(CorpusRow {
            position,
            statistics_title,
            text,
            path: document.path,
            insert: Some(InsertRow { title, source_id }),
        });
    }

    // P-6: prepare and insert one document-aligned batch at a time.  A row is
    // still chunked once (`prepare_row`), but its `PreparedDocument` — the
    // `full_doc` it inserts, chunk content, headings, token strings and spans
    // — is dropped as soon as the batch that holds it has been inserted, so at
    // most `PREPARE_BATCH_DOCUMENTS` of them are resident at once.  Besides
    // those, a build keeps its rows for the whole run and 16 digest bytes per
    // corpus document.  A materialised row borrows its text, statistics title
    // and path from the caller's `corpus`, so it adds no copy of the corpus.  A
    // contentless row owns the text it read from `source_dir`, because the
    // caller's text is not what it chunks: there the corpus is still held
    // twice, and the batch bounds only the prepared documents.  Batches move
    // neither row order nor the `document_id`/`chunk_id` assignment, and every
    // INSERT still runs in corpus order.  The diversity frequencies are only
    // consumed after the last batch, so accumulating them per batch loses
    // nothing.
    let mut chunk_id = 0_i64;
    let mut document_count = 0_i64;
    let mut last_document_id: Option<i64> = None;
    let mut term_frequencies: BTreeMap<String, i64> = BTreeMap::new();
    let documents_total = rows.len();
    (control.progress)(BuildProgress {
        stage: BuildStage::Preparing,
        documents_done: 0,
        documents_total,
        chunks_done: 0,
    });
    for (batch_index, batch) in rows.chunks(PREPARE_BATCH_DOCUMENTS).enumerate() {
        if !control.checkpoint() {
            return Err(BuildError::Cancelled);
        }
        let (prepared_documents, batch_frequencies) = prepare_documents(
            batch,
            options.chunk_chars,
            options.chunk_profile,
            options.index_workers,
            options.profile,
            dictionary,
        )?;
        for (term, count) in batch_frequencies {
            *term_frequencies.entry(term).or_insert(0) += count;
        }
        for prepared in prepared_documents {
            for chunk in &prepared.chunks {
                chunk_id += 1;
                let document_id = (prepared.position + 1) as i64;
                // `document_count` counts the documents that emit a chunk: a
                // front-matter-only document contributes none, exactly like
                // `COUNT(DISTINCT document_id)` over the finished table.
                if last_document_id != Some(document_id) {
                    document_count += 1;
                    last_document_id = Some(document_id);
                }
                let spans = spans_json(&chunk.spans);
                let characters = utf16_length(&chunk.content) as i64;
                if contentless {
                    let start = chunk.spans.first().map_or(0, |span| span.0) as i64;
                    let end = chunk.spans.last().map_or(0, |span| span.1) as i64;
                    chunk_statement.execute(rusqlite::params![
                        chunk_id,
                        document_id,
                        &prepared.title,
                        &chunk.heading,
                        start,
                        end,
                        spans,
                        characters,
                        &prepared.source_id
                    ])?;
                } else {
                    chunk_statement.execute(rusqlite::params![
                        chunk_id,
                        document_id,
                        &prepared.title,
                        &chunk.heading,
                        &chunk.content,
                        &prepared.full_doc,
                        spans,
                        characters,
                        &prepared.source_id
                    ])?;
                }
                fts_statement.execute(rusqlite::params![
                    chunk_id,
                    &prepared.title_tokens,
                    &chunk.heading_tokens,
                    &chunk.body_tokens
                ])?;
            }
        }
        (control.progress)(BuildProgress {
            stage: BuildStage::Inserting,
            documents_done: ((batch_index + 1) * PREPARE_BATCH_DOCUMENTS).min(documents_total),
            documents_total,
            chunks_done: chunk_id as usize,
        });
    }
    drop(chunk_statement);
    drop(fts_statement);
    drop(source_statement);
    if !control.checkpoint() {
        return Err(BuildError::Cancelled);
    }
    (control.progress)(BuildProgress {
        stage: BuildStage::Committing,
        documents_done: documents_total,
        documents_total,
        chunks_done: chunk_id as usize,
    });
    // P-4: build the `document_id` B-tree once from the finished table instead
    // of maintaining it during every chunk INSERT.  The statement text is
    // unchanged, so `sqlite_master` still records the same SQL (Gate D1) and a
    // later read sees the same index.
    tx.execute("CREATE INDEX chunks_document ON chunks(document_id)", [])?;
    tx.execute("INSERT INTO chunk_fts(chunk_fts) VALUES('optimize')", [])?;

    // A rebuild (or a `--force` write into someone else's database) replaces
    // the signature row; the delete is what makes the same-shaped `metadata`
    // table the refusal protects against hold exactly this build's row.
    tx.execute("DELETE FROM metadata", [])?;
    tx.execute("INSERT INTO metadata VALUES(?)", [&expected])?;
    let statistics = load_statistics(
        &tx,
        &StatisticsInput {
            corpus: &rows,
            term_frequencies: &term_frequencies,
            contentless,
            signature: &expected,
            profile: options.profile,
            dictionary,
            total: chunk_id,
            document_count,
        },
    )?;
    write_rust_metadata(
        &tx,
        versions,
        options.profile,
        dictionary.map(DictionaryAnalysis::fingerprint),
    )?;
    if !control.checkpoint() {
        return Err(BuildError::Cancelled);
    }
    tx.commit()?;
    (control.progress)(BuildProgress {
        stage: BuildStage::Committed,
        documents_done: documents_total,
        documents_total,
        chunks_done: chunk_id as usize,
    });
    // The corpus loop visits rows in corpus order, which the CLI sorts by path,
    // but the report's order is a contract of its own: sorted by path.
    issues.sort_by(|left, right| left.path.cmp(&right.path));
    // P-8: the caller takes these statistics directly; `CorpusIndex::open` no
    // longer parses back the JSON row it just wrote.
    Ok(BuildReport { statistics, issues })
}

/// `build` into a temporary sibling that is then renamed over `path`.
///
/// The default `build` rewrites the destination in place, so the destination
/// is mid-write for the length of the transaction (a hot rollback journal) and
/// a read-only open of it is refused.  This entry point instead builds a fresh
/// artifact at `.<name>.tmp-<pid>-<n>` beside `path` and installs it with one
/// `rename(2)`, so a concurrent reader never observes a partial destination.
///
/// The built artifact is a **fresh build**, not an in-place rebuild: it has
/// the same bytes a `build` of the same corpus into a new file writes (the
/// two differ from an in-place rebuild, whose SQLite header counters advance
/// differently).  The destination's signature, schema and rows are otherwise
/// the ones `build` produces for the same inputs.
///
/// # Old-handle contract
///
/// A handle already open on the destination keeps the old inode through its
/// own file descriptor and therefore keeps serving the old corpus after the
/// rename.  Its `(PRAGMA data_version, total_changes)` epoch cannot move (the
/// old inode is not written), so the pool's identity check accepts it: no
/// [`QueryError::IndexReplaced`](crate::QueryError::IndexReplaced) fires and
/// the statistics it cached stay valid for the rows it reads.  A handle opened
/// after the rename sees the new corpus.  This differs from an in-place
/// rebuild, where a live handle is refused with `IndexReplaced`.
///
/// A handle that has not opened its readers yet (the pool a builder returns is
/// cold) has no descriptor on the old inode: when it first queries, the pool's
/// one-time identity check compares the statistics it validated against the
/// file now at the path and refuses with `IndexReplaced` instead of mixing old
/// statistics with new rows.
///
/// # Failure and portability
///
/// The destination is never opened for writing: a failed or cancelled build
/// leaves it byte for byte intact and removes the temporary best-effort.  A
/// process killed mid-build may leave a `.<name>.tmp-<pid>-<n>` (and its
/// zero-byte `-journal`) beside the destination; those files are complete or
/// partial copies, never the destination itself, and are safe to delete.
///
/// A destination whose journal is already hot is recovered with the in-place
/// path instead: SQLite can only roll a hot journal back on a write-capable
/// open, which a rename cannot do, and replacing the database while leaving
/// the old journal beside it would make the new pair read as mid-write.
///
/// `rename(2)` over a file that other processes hold open is POSIX behaviour
/// only.  On Windows the rename fails with a sharing violation while a handle
/// is open, so this function's atomicity across live readers is not portable
/// there; the failed call returns [`BuildError::Swap`] and the destination is
/// untouched.
///
/// The rename replaces the destination directory entry: a symlinked
/// destination becomes the regular artifact.  The in-place `build` opens the
/// path and therefore writes *through* a symlink; this entry point does not
/// follow it.
pub fn build_swap(
    path: &Path,
    corpus: &[Document<'_>],
    fingerprint: &str,
    options: &IndexOptions,
    versions: &RuntimeVersions,
    dictionary: Option<&DictionaryAnalysis>,
) -> Result<Statistics, BuildError> {
    build_swap_with(
        path,
        corpus,
        fingerprint,
        options,
        versions,
        dictionary,
        BuildControl {
            handle: None,
            progress: &mut |_: BuildProgress| {},
        },
    )
}

/// [`build_swap`] with progress events, pause/resume and cancellation.
///
/// The control surface is the one of [`build_with`], applied to the temporary
/// build: a cancelled run returns [`BuildError::Cancelled`], removes the
/// temporary and leaves the destination untouched.
pub fn build_swap_with(
    path: &Path,
    corpus: &[Document<'_>],
    fingerprint: &str,
    options: &IndexOptions,
    versions: &RuntimeVersions,
    dictionary: Option<&DictionaryAnalysis>,
    control: BuildControl<'_>,
) -> Result<Statistics, BuildError> {
    // A hot journal is a database SQLite left mid-write.  Only a
    // write-capable open can play it back, and the swap's rename cannot; the
    // in-place build is the recovery path, so it keeps that case.
    if hot_journal_beside(path).is_some() {
        return build_with(
            path,
            corpus,
            fingerprint,
            options,
            versions,
            dictionary,
            control,
        );
    }
    // The destination must not be a WAL pair: `build_with` refuses that for
    // the temporary, but the temporary has no `-wal`, so the destination is
    // checked here before anything is built (CVE-2026-119375).
    refuse_wal(
        path,
        |path, wal| BuildError::WalBeside { path, wal },
        |path| BuildError::WalMode { path },
    )?;
    let temporary = swap_temporary_path(path)?;
    let statistics = match build_with(
        &temporary,
        corpus,
        fingerprint,
        options,
        versions,
        dictionary,
        control,
    ) {
        Ok(statistics) => statistics,
        Err(error) => {
            discard_swap(&temporary);
            return Err(error);
        }
    };
    // The temporary's rollback journal is inert after the committed build
    // (truncated, never deleted, by `journal_mode=TRUNCATE`), but its name is
    // tied to the temporary: renaming the database alone would leave it
    // orphaned.  Its removal is best-effort; a still-named journal beside a
    // committed database is inert.
    let _ = fs::remove_file(swap_journal(&temporary));
    if let Err(error) = fs::rename(&temporary, path) {
        discard_swap(&temporary);
        return Err(BuildError::Swap {
            path: path.to_owned(),
            error,
        });
    }
    Ok(statistics)
}

/// The names a swap temporary may take: `.<name>.tmp-<pid>-<n>`.
///
/// `n` is a process-wide counter, so one process never reuses a name; a
/// leftover from a killed process with the same pid is skipped rather than
/// reused.
fn swap_temporary_path(destination: &Path) -> Result<PathBuf, BuildError> {
    static SWAP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let Some(name) = destination.file_name() else {
        return Err(BuildError::Swap {
            path: destination.to_owned(),
            error: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the swap destination has no file name",
            ),
        });
    };
    loop {
        let number = SWAP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let mut temporary = OsString::from(".");
        temporary.push(name);
        temporary.push(format!(".tmp-{}-{number}", std::process::id()));
        let candidate = destination.with_file_name(temporary);
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
}

/// The rollback journal SQLite writes beside `path`.
fn swap_journal(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-journal");
    PathBuf::from(name)
}

/// Remove a temporary swap artifact and its journal, best-effort.
fn discard_swap(temporary: &Path) {
    let _ = fs::remove_file(temporary);
    let _ = fs::remove_file(swap_journal(temporary));
}

/// The outcome of [`update_from_directory`].
#[derive(Debug)]
pub struct UpdateReport {
    /// The statistics the rewritten `index_statistics` row holds, equal to the
    /// value a full build of the same final corpus returns.
    pub statistics: Statistics,
    /// The corpus fingerprint the rewritten `metadata.signature` records.
    pub fingerprint: String,
    /// Documents in the deduplicated corpus after the update.
    pub documents: usize,
    /// Files the update added (new keepers).
    pub added: usize,
    /// Files the update re-chunked in place (same `document_id`).
    pub updated: usize,
    /// Documents the update deleted: vanished paths and files that became a
    /// later duplicate of an earlier path.
    pub removed: usize,
    /// Files whose stored `sha256` still matches, so their chunks were kept.
    pub unchanged: usize,
}

/// One document already recorded in `source_files`.
struct IndexedSource {
    document_id: i64,
    sha256: String,
}

/// One added or replaced keeper whose chunks the update writes.
struct SourceChange {
    /// The file's position in the sorted tree walk; it becomes `source_id`,
    /// the value a full build writes for the same path.
    position: usize,
    relative: String,
    title: String,
    text: String,
    sha256: String,
    /// The reused id for a replaced document, or the freshly allocated id for
    /// an added one.
    document_id: i64,
    /// Whether `document_id` already owns `chunks`/`source_files` rows.
    replaced: bool,
}

/// One keeper of the deduplicated corpus; the statistics pass tokenises the
/// title and counts the row, so it needs nothing else.
struct CorpusKeeper {
    relative: String,
    title: String,
}

/// Apply a directory delta to an opt-in incremental index in place
/// (S3-4 of `reviews/2026-12-03-sagwiki-vs-sag2rs/slice-3-index-lifecycle.md`).
///
/// The index must have been built with
/// [`IndexOptions::incremental`](crate::IndexOptions::incremental) and a
/// `source_dir`: its `chunks` table has the contentless layout, its
/// `chunk_fts` was created with `contentless_delete=1`, and `source_files`
/// records one `(document_id, path, sha256)` row per indexed document.  A
/// default (non-incremental) artifact is refused with
/// [`BuildError::NotIncremental`]; changing the layout needs a rebuild.
///
/// # What it does
///
/// Every regular file below `source_dir` is read (a tree walk sorted by path
/// component, symlinks followed, the same walk `sag2-cli build --input <dir>`
/// uses) and hashed.  The update then, inside one transaction:
///
/// * deletes a vanished path's FTS rows by rowid through its `chunks` rows,
///   then its `chunks` and `source_files` rows;
/// * re-chunks a file whose `sha256` changed and replaces its chunk set under
///   the **same** `document_id`;
/// * inserts a new file with `max(document_id) + 1` and chunk ids above
///   `max(chunks.id)`, so an unchanged document's ids never move;
/// * skips a file whose `sha256` matches (its chunks are not touched);
/// * applies the build's duplicate rule (`title + "\n" + text`): a later
///   duplicate is not indexed, so a file that becomes a duplicate is removed
///   and a previously skipped duplicate that becomes the first occurrence is
///   added;
/// * recomputes `index_statistics` from the resulting corpus — `frequencies`
///   from `fts5vocab`, `total`/`document_count` from `chunks`, and the title
///   phrases, aliases and diversity idf from the whole keeper set — and
///   rewrites `metadata.signature` and `rust_index_metadata`;
/// * restores FTS5's persisted BM25 averages record (`N` and the per-column
///   token totals) from the live `%_docsize` rows.  A `contentless_delete=1`
///   delete writes a tombstone and leaves that record counting the removed
///   documents, so without this `sag_stats` and every score would drift from a
///   full rebuild; SQLite's `integrity-check` recomputes the same numbers and
///   the tests pin the repair with it.  No FTS `optimize` runs: the tombstones
///   are skipped by the query iterators, and merging every segment would give
///   up the point of a partial update.
///
/// After a successful update the stored signature is the one
/// [`open`](crate::open)/[`CorpusIndex::open`] computes for the same tree, so
/// an open reuses the artifact instead of rebuilding it.  An unchanged tree
/// touches nothing: when the stored signature already equals the expected one
/// and no file changed, the call returns the loaded statistics without
/// opening a write transaction, so a live handle's `(data_version,
/// total_changes)` epoch does not move and no
/// [`IndexReplaced`](crate::QueryError::IndexReplaced) fires.  A changed tree
/// is a changed corpus: the signature's fingerprint moves, so a handle opened
/// before the update is refused with `IndexReplaced` (its rows and statistics
/// are the previous corpus), and a fresh open sees the new one.
///
/// # Fingerprint and identity
///
/// `fingerprint` is the corpus fingerprint the rewritten signature records.
/// `None` derives it from the walk with this build's directory formula —
/// `sha256` over the sorted `relpath\0sha256(bytes)\n` list, exactly what
/// `sag2-cli build --input <dir>` writes — so a CLI-built index round-trips.
/// A caller that owns a semantic fingerprint passes `Some(value)`; the
/// preflight only requires the stored signature to differ from the expected
/// one in that field, so any corpus identity can be carried forward.  After a
/// partial update the ids no longer equal a fresh build's sequential
/// `position + 1`: compare results by path, span and score, not by id.
///
/// # Transaction and failure
///
/// The walk, the decoding and the empty-document check run before the write
/// transaction; the deletes, inserts, statistics and metadata rewrite run
/// inside one `TRUNCATE`-journal transaction.  Any failure rolls every
/// statement back — the previous index stays byte-identical and searchable —
/// and a process killed mid-transaction leaves a hot journal the next
/// write-capable open recovers.  The update is in place: unlike
/// [`build_swap`] it does not write a sibling and rename, because copying the
/// whole artifact would give up the point of a partial write.
///
/// # Limits
///
/// The walk is the unfiltered one, so an index built with `sag2-cli build
/// --walk-policy` is not reproduced: the update would add the files the policy
/// excluded.  Every file must be readable and valid UTF-8 (an incremental
/// index has no `!unreadable` fingerprint marker to skip); the first failure
/// aborts before any write.  A JSONL (materialised) corpus and a
/// `--skip-invalid` build are therefore not updatable in place.
pub fn update_from_directory(
    path: &Path,
    source_dir: &Path,
    fingerprint: Option<&str>,
    options: &IndexOptions,
    versions: &RuntimeVersions,
    dictionary: Option<&DictionaryAnalysis>,
) -> Result<UpdateReport, BuildError> {
    refuse_wal(
        path,
        |path, wal| BuildError::WalBeside { path, wal },
        |path| BuildError::WalMode { path },
    )?;
    let existing = inspect(path)?;
    if !existing.file_exists {
        return Err(OpenError::MissingDatabase(path.to_owned()).into());
    }
    if let Some(journal) = &existing.hot_journal {
        return Err(OpenError::HotJournal {
            journal: journal.clone(),
        }
        .into());
    }
    let stored = existing
        .signature
        .clone()
        .ok_or(OpenError::MissingSignature)?;
    match ownership(path, &existing)? {
        Ownership::Owned => {}
        Ownership::Foreign(tables) => return Err(OpenError::NotAnIndex { tables }.into()),
        Ownership::Drift(tables) => return Err(OpenError::SchemaDrift { tables }.into()),
    }
    let mut db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    if !matches!(chunks_layout(&db)?, ChunksLayout::Contentless) {
        return Err(BuildError::NotIncremental);
    }
    let has_source_files: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='source_files')",
        [],
        |row| row.get(0),
    )?;
    let fts_statement: Option<String> = db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='chunk_fts'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let deletable = fts_statement.is_some_and(|statement| {
        statement
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect::<String>()
            .contains("contentless_delete=1")
    });
    if !has_source_files || !deletable {
        return Err(BuildError::NotIncremental);
    }
    // The provenance the build certified: another tokenizer, profile or
    // dictionary would produce a different token stream, so it is refused
    // rather than mixed into the existing rows.
    let metadata = existing
        .rust_metadata
        .as_ref()
        .ok_or(OpenError::MissingVersionKey("format_version"))?;
    check_versions(
        metadata,
        versions,
        options.profile,
        dictionary.map(DictionaryAnalysis::fingerprint),
    )?;

    let mut indexed: BTreeMap<String, IndexedSource> = BTreeMap::new();
    {
        let mut statement = db.prepare("SELECT document_id, path, sha256 FROM source_files")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            indexed.insert(
                row.get(1)?,
                IndexedSource {
                    document_id: row.get(0)?,
                    sha256: row.get(2)?,
                },
            );
        }
    }
    let mut next_document = indexed
        .values()
        .map(|source| source.document_id)
        .max()
        .unwrap_or(0)
        + 1;

    let mut files = Vec::new();
    collect_source_files(source_dir, &mut files)?;
    files.sort();
    let mut digest = Sha256::new();
    let mut seen: HashSet<[u8; 16]> = HashSet::new();
    let mut keepers: Vec<CorpusKeeper> = Vec::new();
    let mut changes: Vec<SourceChange> = Vec::new();
    let mut removed_ids: Vec<i64> = Vec::new();
    let mut term_frequencies: BTreeMap<String, i64> = BTreeMap::new();
    let mut added = 0_usize;
    let mut updated = 0_usize;
    let mut removed = 0_usize;
    let mut unchanged = 0_usize;
    for (position, file) in files.iter().enumerate() {
        let relative = file
            .strip_prefix(source_dir)
            .unwrap_or(file)
            .to_string_lossy()
            .into_owned();
        let title = file
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .filter(|stem| !stem.is_empty())
            .unwrap_or_else(|| relative.clone());
        let bytes = fs::read(file).map_err(|error| BuildError::Io {
            path: file.clone(),
            error,
        })?;
        let sha256 = sha256_hex(&bytes);
        let text =
            String::from_utf8(bytes).map_err(|_| BuildError::NotUtf8 { path: file.clone() })?;
        digest.update(relative.as_bytes());
        digest.update([0]);
        digest.update(sha256.as_bytes());
        digest.update(b"\n");
        let title = py_strip(&title);
        if title.is_empty() || py_strip(&text).is_empty() {
            return Err(BuildError::EmptyDocument { position });
        }
        // The build's duplicate rule: the first corpus-order occurrence of
        // `title + "\n" + text` is indexed, a later one is not.  The walk is
        // sorted like the build's corpus, so this is the same keeper.
        if !seen.insert(full_doc_digest(title, &text)) {
            if let Some(source) = indexed.remove(&relative) {
                removed_ids.push(source.document_id);
                removed += 1;
            }
            continue;
        }
        keepers.push(CorpusKeeper {
            relative: relative.clone(),
            title: title.to_owned(),
        });
        for term in diversity_tokens(&text).into_iter().collect::<BTreeSet<_>>() {
            *term_frequencies.entry(term).or_insert(0) += 1;
        }
        match indexed.remove(&relative) {
            Some(source) if source.sha256 == sha256 => unchanged += 1,
            Some(source) => {
                updated += 1;
                changes.push(SourceChange {
                    position,
                    relative,
                    title: title.to_owned(),
                    text,
                    sha256,
                    document_id: source.document_id,
                    replaced: true,
                });
            }
            None => {
                added += 1;
                changes.push(SourceChange {
                    position,
                    relative,
                    title: title.to_owned(),
                    text,
                    sha256,
                    document_id: next_document,
                    replaced: false,
                });
                next_document += 1;
            }
        }
    }
    for source in indexed.into_values() {
        removed_ids.push(source.document_id);
        removed += 1;
    }

    let fingerprint = match fingerprint {
        Some(fingerprint) => fingerprint.to_owned(),
        None => digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    };
    let expected = signature_with(
        &fingerprint,
        options.chunk_chars,
        Some(source_dir),
        options.chunk_profile,
    );
    // Only the corpus fingerprint may differ: the other components are the
    // analysis contract the stored rows were produced under.  A no-op update
    // (same fingerprint, no changed file) is handled before any write.
    if let Some(field) = crate::signature::changed_analysis_field(&expected, &stored) {
        return Err(BuildError::SignatureMismatch {
            field,
            stored: crate::signature::field_value(&stored, field).unwrap_or(stored),
            requested: crate::signature::field_value(&expected, field).unwrap_or(expected),
        });
    }
    if changes.is_empty() && removed_ids.is_empty() && stored == expected {
        if let Ok(statistics) = crate::statistics::load(&db, &stored) {
            return Ok(UpdateReport {
                statistics,
                fingerprint,
                documents: keepers.len(),
                added,
                updated,
                removed,
                unchanged,
            });
        }
        // A missing or stale statistics row is repaired by the rewrite below.
    }

    db.execute_batch("PRAGMA journal_mode=TRUNCATE; PRAGMA temp_store=MEMORY;")?;
    let tx = db.transaction()?;
    {
        let mut delete_fts = tx.prepare(
            "DELETE FROM chunk_fts WHERE rowid IN (SELECT id FROM chunks WHERE document_id=?)",
        )?;
        let mut delete_chunks = tx.prepare("DELETE FROM chunks WHERE document_id=?")?;
        let mut delete_source = tx.prepare("DELETE FROM source_files WHERE document_id=?")?;
        for document_id in &removed_ids {
            delete_fts.execute(rusqlite::params![document_id])?;
            delete_chunks.execute(rusqlite::params![document_id])?;
            delete_source.execute(rusqlite::params![document_id])?;
        }
        for change in changes.iter().filter(|change| change.replaced) {
            delete_fts.execute(rusqlite::params![change.document_id])?;
            delete_chunks.execute(rusqlite::params![change.document_id])?;
        }
    }
    let mut chunk_id: i64 = tx.query_row("SELECT COALESCE(MAX(id), 0) FROM chunks", [], |row| {
        row.get(0)
    })?;
    let mut chunk_statement = tx.prepare("INSERT INTO chunks VALUES(?,?,?,?,?,?,?,?,?)")?;
    let mut fts_insert =
        tx.prepare("INSERT INTO chunk_fts(rowid,title,heading,body) VALUES(?,?,?,?)")?;
    let mut source_insert = tx.prepare("INSERT INTO source_files VALUES(?,?,?)")?;
    let mut source_update = tx.prepare("UPDATE source_files SET sha256=? WHERE document_id=?")?;
    for batch in changes.chunks(PREPARE_BATCH_DOCUMENTS) {
        let rows: Vec<CorpusRow<'_>> = batch
            .iter()
            .map(|change| CorpusRow {
                position: change.position,
                statistics_title: py_strip(&change.title),
                text: Cow::Borrowed(change.text.as_str()),
                path: Some(change.relative.as_str()),
                insert: Some(InsertRow {
                    title: py_strip(&change.title),
                    source_id: Cow::Owned(change.position.to_string()),
                }),
            })
            .collect();
        let (prepared_documents, _) = prepare_documents(
            &rows,
            options.chunk_chars,
            options.chunk_profile,
            options.index_workers,
            options.profile,
            dictionary,
        )?;
        for (prepared, change) in prepared_documents.into_iter().zip(batch) {
            if change.replaced {
                source_update.execute(rusqlite::params![&change.sha256, change.document_id])?;
            } else {
                source_insert.execute(rusqlite::params![
                    change.document_id,
                    &change.relative,
                    &change.sha256
                ])?;
            }
            for chunk in &prepared.chunks {
                chunk_id += 1;
                let start = chunk.spans.first().map_or(0, |span| span.0) as i64;
                let end = chunk.spans.last().map_or(0, |span| span.1) as i64;
                chunk_statement.execute(rusqlite::params![
                    chunk_id,
                    change.document_id,
                    &prepared.title,
                    &chunk.heading,
                    start,
                    end,
                    spans_json(&chunk.spans),
                    utf16_length(&chunk.content) as i64,
                    &prepared.source_id
                ])?;
                fts_insert.execute(rusqlite::params![
                    chunk_id,
                    &prepared.title_tokens,
                    &chunk.heading_tokens,
                    &chunk.body_tokens
                ])?;
            }
        }
    }
    drop(chunk_statement);
    drop(fts_insert);
    drop(source_insert);
    drop(source_update);
    // A contentless delete leaves the row's entries in the FTS segments until
    // a merge; `sag_stats`/`sag_bm25` must not see them.  The repaired
    // averages record fixes `N`/`avgdl`; the FTS iterators skip the tombstoned
    // entries, so `df` and the per-row frequencies are already the live ones.
    // No `optimize` here: that merge is linear in the index size and was the
    // cost a partial update exists to avoid (S3-4).  The tests pin the result
    // with SQLite's own `integrity-check`.
    rewrite_fts_averages(&tx)?;

    let total: i64 = tx.query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))?;
    let document_count: i64 = tx.query_row(
        "SELECT COUNT(DISTINCT document_id) FROM chunks",
        [],
        |row| row.get(0),
    )?;
    let statistics_rows: Vec<CorpusRow<'_>> = keepers
        .iter()
        .map(|keeper| CorpusRow {
            position: 0,
            statistics_title: py_strip(&keeper.title),
            text: Cow::Borrowed(""),
            path: Some(keeper.relative.as_str()),
            insert: None,
        })
        .collect();
    let statistics = load_statistics(
        &tx,
        &StatisticsInput {
            corpus: &statistics_rows,
            term_frequencies: &term_frequencies,
            contentless: true,
            signature: &expected,
            profile: options.profile,
            dictionary,
            total,
            document_count,
        },
    )?;
    tx.execute("DELETE FROM metadata", [])?;
    tx.execute("INSERT INTO metadata VALUES(?)", [&expected])?;
    write_rust_metadata(
        &tx,
        versions,
        options.profile,
        dictionary.map(DictionaryAnalysis::fingerprint),
    )?;
    tx.commit()?;
    Ok(UpdateReport {
        statistics,
        fingerprint,
        documents: keepers.len(),
        added,
        updated,
        removed,
        unchanged,
    })
}

/// Restore the FTS5 "averages" record to the live row set after a partial
/// update.
///
/// # Why this exists
///
/// `sag_stats`/`sag_bm25` (`crates/sag2-rank-sys/vendor/sag_rank.c`) take
/// `N` and `avgdl` from FTS5's `xRowCount` and `xColumnTotalSize`, which read
/// the persisted **averages** record (`%_data` rowid 1: a varint row count
/// followed by one varint token count per user column).  A normal FTS5 delete
/// decrements that record, but a `contentless_delete=1` delete only writes a
/// tombstone: `sqlite3Fts5StorageDelete` dispatches to
/// `fts5StorageContentlessDelete`, which never touches `nTotalRow` or
/// `aTotalSize`.  Without this repair an update that deletes one document and
/// replaces another keeps counting their rows and tokens for ever, so `N` and
/// `avgdl` diverge from a full rebuild (measured: 5 rows / 21 tokens instead of
/// 3 / 13 in the fixture) and every score drifts.  `optimize` does not help:
/// segment merges drop the tombstoned entries but never recompute the averages.
///
/// # How
///
/// `%_docsize` is the authoritative per-chunk token count: an insert writes one
/// row per chunk (one varint per column), and a delete removes it, tombstones
/// or not.  Summing its live rows therefore gives exactly the values a rebuild
/// writes, and encoding them the way `sqlite3Fts5StorageSaveTotals` does restores
/// the record.  SQLite's own `INSERT INTO chunk_fts(chunk_fts)
/// VALUES('integrity-check')` recomputes both numbers from the index and
/// compares them with this record, so the tests pin the repair with SQLite's
/// checker rather than with a second implementation of ours.
///
/// The `'flush'` command is load-bearing: it persists FTS5's stale in-memory
/// totals and clears `bTotalsValid`, so the transaction's own `xSync` at commit
/// cannot overwrite the repaired record.
///
/// The format is the pinned [`SQLITE_VERSION`](crate::SQLITE_VERSION)
/// (3.50.2, equal to the bundled amalgamation): `%_data` rowid 1 is
/// `FTS5_AVERAGES_ROWID`, `%_docsize.sz` is `[varint per column]`, and both use
/// `sqlite3Fts5BufferAppendVarint`'s encoding (implemented below).  This is the
/// only place the crate reads or writes an FTS5 shadow table directly.
fn rewrite_fts_averages(tx: &Transaction<'_>) -> Result<(), BuildError> {
    tx.execute("INSERT INTO chunk_fts(chunk_fts) VALUES('flush')", [])?;
    let columns: i64 = tx.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('chunk_fts')",
        [],
        |row| row.get(0),
    )?;
    let mut row_count: i64 = 0;
    let mut sizes: Vec<i64> = vec![0; usize::try_from(columns).unwrap_or(0)];
    {
        let mut statement = tx.prepare("SELECT sz FROM chunk_fts_docsize")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let blob: Vec<u8> = row.get(0)?;
            row_count += 1;
            let mut offset = 0;
            for size in &mut sizes {
                let value = get_fts_varint(&blob, &mut offset).ok_or(BuildError::CorruptFts {
                    table: "chunk_fts_docsize",
                })?;
                *size += value;
            }
        }
    }
    let mut record = Vec::new();
    put_fts_varint(&mut record, row_count);
    for size in sizes {
        put_fts_varint(&mut record, size);
    }
    tx.execute(
        "INSERT OR REPLACE INTO chunk_fts_data(id, block) VALUES(1, ?)",
        rusqlite::params![record],
    )?;
    Ok(())
}

/// Read one SQLite varint (`sqlite3GetVarint`) from `bytes` at `offset`.
fn get_fts_varint(bytes: &[u8], offset: &mut usize) -> Option<i64> {
    let mut value: u64 = 0;
    for index in 0..9 {
        let byte = *bytes.get(*offset)?;
        *offset += 1;
        if index == 8 {
            return Some(((value << 8) | u64::from(byte)) as i64);
        }
        value = (value << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Some(value as i64);
        }
    }
    None
}

/// Append `value` in SQLite's varint encoding (`sqlite3PutVarint`).
fn put_fts_varint(record: &mut Vec<u8>, value: i64) {
    let mut value = value as u64;
    if value & 0xff00_0000_0000_0000 != 0 {
        let mut buffer = [0_u8; 9];
        buffer[8] = value as u8;
        value >>= 8;
        for index in (0..8).rev() {
            buffer[index] = (value & 0x7f) as u8 | 0x80;
            value >>= 7;
        }
        record.extend_from_slice(&buffer);
        return;
    }
    let mut buffer = [0_u8; 10];
    let mut length = 0;
    loop {
        buffer[length] = (value & 0x7f) as u8 | 0x80;
        length += 1;
        value >>= 7;
        if value == 0 {
            break;
        }
    }
    // The least-significant group is written last and carries no continuation
    // bit; the others keep it.  `& 0x7f` on the first byte and the reversed
    // copy are `sqlite3PutVarint`'s exact output.
    buffer[0] &= 0x7f;
    record.extend(buffer[..length].iter().rev());
}

/// Every non-directory entry below `directory`, recursively, sorted.
///
/// The same walk `sag2-cli`'s directory corpus uses: entries are sorted per
/// directory, a symlink to a directory is recursed into and a symlink to a
/// file is read through (`Path::is_dir` and `fs::read` follow links), and the
/// caller sorts the whole list by path component.
fn collect_source_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), BuildError> {
    let entries = fs::read_dir(directory).map_err(|error| BuildError::Io {
        path: directory.to_owned(),
        error,
    })?;
    let mut entries: Vec<PathBuf> = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .map_err(|error| BuildError::Io {
            path: directory.to_owned(),
            error,
        })?;
    entries.sort();
    for entry in entries {
        if entry.is_dir() {
            collect_source_files(&entry, files)?;
        } else {
            files.push(entry);
        }
    }
    Ok(())
}

/// One row of the corpus iteration `_load_statistics` performs
/// (`sag2.py:328-401`), carrying what the insert pass needs from the same walk.
///
/// The statistics and the insert pass chunk this row once each; `path` keeps
/// the raw value both resolve for themselves.
///
/// A row borrows from the caller's corpus instead of copying it, so the rows
/// of a materialised build add no second corpus to the peak: the statistics
/// title, the path and the text are slices of the row's [`Document`].  Only a
/// contentless build owns its text, because it chunks what it read from
/// `source_dir`, not the caller's.
struct CorpusRow<'a> {
    position: usize,
    /// The title `_load_statistics` tokenises and folds into a name: the raw
    /// one for a materialised index, the stripped one for a contentless one
    /// (`sag2.py:328-401`, `:356-367`).
    statistics_title: &'a str,
    /// The text both passes chunk.
    text: Cow<'a, str>,
    /// The raw row path.  `chunk_document` resolves its own `None` to
    /// `"document.md"`; the insert pass resolves `None` to `"document.txt"`
    /// (design §9 R13), so the two chunkings agree only when this is `Some`.
    path: Option<&'a str>,
    /// What the insert pass writes; `None` for a duplicate a materialised
    /// build skips after folding it into the statistics.
    insert: Option<InsertRow<'a>>,
}

/// The insert inputs of a row that is not a skipped duplicate: the parts
/// `_prepare_index_document` parallelises (`sag2.py:163-175`, `:274-282`).
/// `full_doc` is built from `title` and the row's text when the row is
/// prepared, so one batch's worth exists at a time instead of one per row.
struct InsertRow<'a> {
    /// The stripped title `full_doc` starts with.
    title: &'a str,
    /// Borrowed from a textual `idx`, owned for the position fallback.
    source_id: Cow<'a, str>,
}

struct PreparedChunk {
    heading: String,
    content: String,
    spans: Vec<(usize, usize)>,
    heading_tokens: String,
    body_tokens: String,
}

struct PreparedDocument {
    position: usize,
    title: String,
    full_doc: String,
    source_id: String,
    title_tokens: String,
    chunks: Vec<PreparedChunk>,
}

/// Whether an existing `metadata` table has a schema other than this build's.
///
/// A rebuild replaces the index, and a drifted `metadata` (its `signature`
/// column renamed or dropped) would make the signature insert fail.  Only that
/// table is dropped and recreated: a missing table and a healthy one keep the
/// `CREATE TABLE IF NOT EXISTS` path, so a fresh artifact is byte-identical to
/// earlier releases.
fn metadata_needs_recreating(db: &Connection) -> Result<bool, rusqlite::Error> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='metadata')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(false);
    }
    let mut statement =
        db.prepare("SELECT name FROM pragma_table_info('metadata') ORDER BY cid")?;
    let columns: Vec<String> = statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(columns != ["signature"])
}

/// Chunk and tokenise one row, returning its insert document (when the row
/// inserts) and its diversity terms.
///
/// `terms` are the row's contribution to the diversity idf: its whole text.
/// The statistics chunks add nothing.  Chunk content is cut from that same
/// text along `sentence_ranges` / Markdown block boundaries, which are always
/// non-alphanumeric (sentence punctuation or `'\n'`), so a span boundary never
/// splits an alphanumeric run; adjacent and overlapping spans are merged into
/// one contiguous slice first (`sag2_core::chunk`), and every remaining seam
/// carries either `needs_gap`'s non-alphanumeric `"\n\n"` or a newline that
/// already ends one side, so no run is split there either.  Hence
/// `diversity_tokens(chunk.content) ⊆ diversity_tokens(text)`
/// (`tests/diversity_subset.rs`).  Every row has them; only a row with insert
/// inputs keeps the chunks.
fn prepare_row(
    row: &CorpusRow<'_>,
    chunk_chars: usize,
    chunk_profile: ChunkProfile,
    profile: Profile,
    dictionary: Option<&DictionaryAnalysis>,
) -> Result<(Option<PreparedDocument>, BTreeSet<String>), BuildError> {
    let chunks = chunk_document_with(&row.text, chunk_chars, row.path, chunk_profile)
        .map_err(BuildError::Chunk)?;
    let terms: BTreeSet<String> = diversity_tokens(&row.text).into_iter().collect();
    // The deleted per-chunk pass was redundant only while every statistics
    // chunk's terms are whole-document terms.  Assert that premise in debug
    // builds so a changed separator or chunking policy fails loudly instead of
    // silently dropping diversity terms; release builds carry no check.  The
    // debug differential (`tools/differential/run.py`) builds every seed
    // corpus and gate C's search stage builds its corpora, so both exercise
    // this on real input; gate A only opens prebuilt fixtures, gate B is
    // sortkeys, and gate D's default fixture is the tokenizer.
    #[cfg(debug_assertions)]
    {
        let path = row.path.unwrap_or("document.md");
        for (index, chunk) in chunks.iter().enumerate() {
            for token in diversity_tokens(&chunk.content) {
                debug_assert!(
                    terms.contains(&token),
                    "statistics chunk {index} (path {path:?}): token {token:?} is not a \
                     whole-document term, so the removed per-chunk diversity pass was not \
                     redundant for this input"
                );
            }
        }
    }
    let Some(insert) = &row.insert else {
        return Ok((None, terms));
    };
    // A path-bearing row resolves both chunk paths to the same value, so the
    // statistics chunking above is the insert chunking.  A pathless row does
    // not (`"document.md"` versus `"document.txt"`), so it chunks again.  A
    // present null arrives as `Some("")` from the JSONL loader and therefore
    // takes neither `document.txt` nor a second pass: both sides chunk it as
    // `document.md`.
    let chunks = match row.path {
        Some(_) => chunks,
        None => chunk_document_with(
            &row.text,
            chunk_chars,
            Some(INSERT_CHUNK_PATH),
            chunk_profile,
        )
        .map_err(BuildError::Chunk)?,
    };
    Ok((
        Some(PreparedDocument {
            position: row.position,
            title: insert.title.to_owned(),
            // The bytes the first pass keyed the duplicate set on.
            full_doc: format!("{}\n{}", insert.title, row.text),
            source_id: insert.source_id.to_string(),
            title_tokens: join_tokens(insert.title, profile, dictionary)?,
            chunks: chunks
                .into_iter()
                .map(|chunk| {
                    Ok(PreparedChunk {
                        heading_tokens: join_tokens(&chunk.heading, profile, dictionary)?,
                        body_tokens: join_tokens(&chunk.content, profile, dictionary)?,
                        heading: chunk.heading,
                        content: chunk.content,
                        spans: chunk.spans,
                    })
                })
                .collect::<Result<Vec<_>, BuildError>>()?,
        }),
        terms,
    ))
}

/// Documents prepared and inserted together by `build` (P-6).
///
/// The batch bounds the live `PreparedDocument` set: at most this many rows
/// have their chunk content, headings, token strings and spans resident at
/// once.  256 turns the benchmark corpus (2000 documents) into eight batches —
/// about an eighth of the former peak — while staying far above ordinary
/// `index_workers` values so a batch still feeds every worker.  Smaller batches
/// would only add per-batch thread scopes and frequency merges.
const PREPARE_BATCH_DOCUMENTS: usize = 256;

/// Prepare one document-aligned batch: `index_workers` contiguous slices,
/// reassembled in batch order so the inserted rows are byte-identical to the
/// single-threaded build (design §2.5: `index_workers > 1` may only change
/// throughput).
///
/// Returns the batch's insert documents in batch order and, per diversity
/// term, the number of rows in the batch that contain it.  `build` accumulates
/// those counts across batches before `load_statistics` reads them.
fn prepare_documents(
    batch: &[CorpusRow<'_>],
    chunk_chars: usize,
    chunk_profile: ChunkProfile,
    index_workers: usize,
    profile: Profile,
    dictionary: Option<&DictionaryAnalysis>,
) -> Result<(Vec<PreparedDocument>, BTreeMap<String, i64>), BuildError> {
    let workers = index_workers.max(1).min(batch.len().max(1));
    if workers <= 1 {
        let mut documents = Vec::new();
        let mut frequencies = BTreeMap::new();
        for row in batch {
            let (document, terms) =
                prepare_row(row, chunk_chars, chunk_profile, profile, dictionary)?;
            documents.extend(document);
            for term in terms {
                *frequencies.entry(term).or_insert(0) += 1;
            }
        }
        return Ok((documents, frequencies));
    }
    let stride = batch.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let handles: Vec<_> = batch
            .chunks(stride)
            .map(|slice| {
                scope.spawn(move || {
                    let mut documents = Vec::new();
                    let mut frequencies: BTreeMap<String, i64> = BTreeMap::new();
                    for row in slice {
                        let (document, terms) =
                            prepare_row(row, chunk_chars, chunk_profile, profile, dictionary)?;
                        documents.extend(document);
                        for term in terms {
                            *frequencies.entry(term).or_insert(0) += 1;
                        }
                    }
                    Ok::<_, BuildError>((documents, frequencies))
                })
            })
            .collect();
        let mut prepared = Vec::with_capacity(batch.len());
        let mut frequencies = BTreeMap::new();
        for handle in handles {
            let (documents, worker_frequencies) =
                handle.join().expect("an index worker panicked")?;
            prepared.extend(documents);
            for (term, count) in worker_frequencies {
                *frequencies.entry(term).or_insert(0) += count;
            }
        }
        Ok((prepared, frequencies))
    })
}

fn spans_json(spans: &[(usize, usize)]) -> String {
    compact_json(&Value::Array(
        spans
            .iter()
            .map(|&(start, end)| {
                Value::Array(vec![Value::Int(start as i64), Value::Int(end as i64)])
            })
            .collect(),
    ))
}

fn join_tokens(
    text: &str,
    profile: Profile,
    dictionary: Option<&DictionaryAnalysis>,
) -> Result<String, BuildError> {
    Ok(tokenize_with_segmenter(profile, text, dictionary)?.join(" "))
}

/// The build inputs `_load_statistics` reads, grouped so the helper takes one
/// value beside its transaction (`sag2.py:328-401`).
#[derive(Clone, Copy)]
struct StatisticsInput<'a> {
    /// The corpus rows the statistics derive from.
    corpus: &'a [CorpusRow<'a>],
    /// Per diversity term, the number of corpus documents that contain it,
    /// counted from the single chunking pass and accumulated across batches
    /// (`prepare_documents` / `build`).
    term_frequencies: &'a BTreeMap<String, i64>,
    /// Whether the build is contentless (`source_statistics_complete`).
    contentless: bool,
    /// The index signature the statistics row is keyed by.
    signature: &'a str,
    /// The analysis profile.
    profile: Profile,
    /// The dictionary the profile analyses with.
    dictionary: Option<&'a DictionaryAnalysis>,
    /// The chunk count the build inserted.
    total: i64,
    /// The number of documents that emitted a chunk.
    document_count: i64,
}

/// `sag2.py:328-401` `_load_statistics`.
fn load_statistics(
    tx: &Transaction<'_>,
    input: &StatisticsInput<'_>,
) -> Result<Statistics, BuildError> {
    let StatisticsInput {
        corpus,
        term_frequencies,
        contentless,
        signature,
        profile,
        dictionary,
        total,
        document_count,
    } = *input;
    tx.execute_batch(
        "DROP TABLE IF EXISTS index_statistics;
         CREATE TABLE index_statistics (signature TEXT PRIMARY KEY, data TEXT NOT NULL);",
    )?;

    // `self.frequencies` is the FTS5 `body` document frequency
    // (`sag2.py:348-352`).  `fts5vocab` yields terms in segment order, which
    // is an implementation detail; `ORDER BY term` pins the JSON key order so
    // rebuilds stay byte-identical.
    tx.execute(
        "CREATE VIRTUAL TABLE temp.vocab USING fts5vocab(main,chunk_fts,'col')",
        [],
    )?;
    let mut frequency_rows: Vec<(String, i64)> = Vec::new();
    {
        let mut statement =
            tx.prepare("SELECT term, doc FROM temp.vocab WHERE col='body' ORDER BY term")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            frequency_rows.push((row.get(0)?, row.get(1)?));
        }
    }
    // P-1: `ORDER BY term` yields unique ascending keys, so the JSON object is
    // appended in query order instead of scanning for each insert.
    let mut frequencies = Object::with_capacity(frequency_rows.len());
    let mut frequency_lookup: BTreeMap<String, i64> = BTreeMap::new();
    // F1-fix-2: the append-only form above is valid only while the query yields
    // strictly ascending unique keys — `ORDER BY term` under SQLite's default
    // BINARY collation is byte order, which is the order `str` compares in, and
    // one row per term makes them unique.  Debug builds assert that premise, so
    // a changed query plan fails loudly instead of writing a mis-ordered row;
    // release builds carry no check.
    #[cfg(debug_assertions)]
    let mut previous_term: Option<String> = None;
    for (term, count) in frequency_rows {
        #[cfg(debug_assertions)]
        {
            if let Some(previous) = previous_term.as_deref() {
                debug_assert!(
                    previous < term.as_str(),
                    "temp.vocab `ORDER BY term` must be strictly ascending and unique, \
                     got {previous:?} before {term:?}"
                );
            }
            previous_term = Some(term.clone());
        }
        frequencies.push(term.as_str(), Value::Int(count));
        frequency_lookup.insert(term, count);
    }

    let mut title_phrases: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for document in corpus {
        let words = tokenize_with_segmenter(profile, document.statistics_title, dictionary)?;
        if words.len() >= 2 {
            title_phrases.insert(words);
        }
        let name = sag2_core::casefold(&sag2_core::nfkc(document.statistics_title));
        names
            .entry(fold_latin_accents(&name))
            .or_default()
            .insert(name);
    }
    let count = corpus.len() as i64;
    let aliases: BTreeMap<String, String> = names
        .into_iter()
        .filter_map(|(alias, values)| {
            if values.len() == 1 && !values.contains(&alias) {
                values.into_iter().next().map(|value| (alias, value))
            } else {
                None
            }
        })
        .collect();

    let mut data = Object::new();
    data.insert("frequencies", Value::Object(frequencies));
    data.insert("total", Value::Int(total));
    data.insert("document_count", Value::Int(document_count));
    data.insert(
        "title_phrases",
        Value::Array(
            title_phrases
                .iter()
                .map(|phrase| {
                    Value::Array(phrase.iter().map(|word| Value::Str(word.clone())).collect())
                })
                .collect(),
        ),
    );

    // P-1: both `BTreeMap`-derived objects below iterate in unique ascending
    // key order, so they are appended with a known capacity.
    let mut alias_object = Object::with_capacity(aliases.len());
    for (alias, value) in &aliases {
        alias_object.push(alias.as_str(), Value::Str(value.clone()));
    }
    let mut diversity_idf_object = Object::with_capacity(term_frequencies.len());
    let mut diversity_idf: BTreeMap<String, f64> = BTreeMap::new();
    for (term, frequency) in term_frequencies {
        let idf = ((1.0 + count as f64) / (1.0 + *frequency as f64)).ln() + 1.0;
        diversity_idf_object.push(term.as_str(), Value::Float(idf));
        diversity_idf.insert(term.clone(), stored_float(idf));
    }
    data.insert("aliases", Value::Object(alias_object));
    data.insert("diversity_idf", Value::Object(diversity_idf_object));
    data.insert("source_statistics_complete", Value::Bool(contentless));

    tx.execute(
        "INSERT INTO index_statistics VALUES(?,?)",
        rusqlite::params![signature, compact_json(&Value::Object(data))],
    )?;
    let statistics = Statistics {
        frequencies: frequency_lookup,
        total,
        document_count,
        title_phrases,
        aliases,
        diversity_idf,
        source_statistics_complete: contentless,
    };
    // P-8/AC6: the value handed to the caller is the one the row encodes.  The
    // assertion parses the row back in debug builds (tests and gate runs), so
    // any divergence between the in-memory statistics and the stored JSON fails
    // loudly instead of silently serving a different corpus view.
    #[cfg(debug_assertions)]
    {
        let stored = crate::statistics::load(tx, signature)
            .expect("the index_statistics row just written must parse");
        debug_assert_eq!(
            stored, statistics,
            "the in-memory statistics must equal the stored index_statistics row"
        );
    }
    Ok(statistics)
}

/// The v1 `rust_index_metadata` rows (design §3.3).
///
/// The ten design keys are unconditional.  The multilingual plan's provenance
/// keys are written only when they carry information: a [`Profile::Sag2ZhV1`]
/// index records none of them (ten rows), because an absent `analysis` row reads
/// back as `sag2-zh-v1` and an absent `analysis_dict` row as `none` (see
/// [`crate::recorded_profile`]).  A dictionary-free multilingual profile records
/// `analysis` and `analysis_version` (twelve rows), and a dictionary-backed one
/// adds `analysis_dict` (thirteen).  That keeps a default index at exactly the
/// key set Gate D certifies.
fn write_rust_metadata(
    tx: &Transaction<'_>,
    versions: &RuntimeVersions,
    profile: Profile,
    dictionary: Option<&str>,
) -> Result<(), rusqlite::Error> {
    tx.execute_batch(
        "DROP TABLE IF EXISTS rust_index_metadata;
         CREATE TABLE rust_index_metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )?;
    let mut rows: Vec<(&str, &str)> = vec![
        ("format_version", crate::open::FORMAT_VERSION_STR),
        ("tokenizer_version", versions.tokenizer_version),
        ("chunk_policy_version", versions.chunk_policy_version),
        ("jieba_dict_sha256", versions.jieba_dict_sha256),
        ("unicode_version", versions.unicode_version),
        ("uca_version", versions.uca_version),
        ("uca_keys_sha256", versions.uca_keys_sha256),
        ("sqlite_version", versions.sqlite_version),
        ("sag_rank_sha256", versions.sag_rank_sha256),
        ("sag2_rs_version", versions.sag2_rs_version),
    ];
    if profile != Profile::Sag2ZhV1 {
        rows.push((crate::open::ANALYSIS_KEY, profile.as_str()));
        rows.push((
            crate::open::ANALYSIS_VERSION_KEY,
            crate::open::MULTILINGUAL_VERSION,
        ));
        let fingerprint = dictionary.unwrap_or(crate::open::ANALYSIS_DICT_NONE);
        if fingerprint != crate::open::ANALYSIS_DICT_NONE {
            rows.push((crate::open::ANALYSIS_DICT_KEY, fingerprint));
        }
    }
    let mut statement = tx.prepare("INSERT INTO rust_index_metadata VALUES(?,?)")?;
    for (key, value) in rows {
        statement.execute(rusqlite::params![key, value])?;
    }
    Ok(())
}

/// `sag2.py:110-119` `fold_latin_accents`.
///
/// The only property the reference reads from the Unicode database beyond
/// decomposition is `"LATIN" in unicodedata.name(char, "")`.  The ranges below
/// are the exact answer for CPython 3.12.11 / Unicode 15.0.0 (51 ranges,
/// generated with `unicodedata.name`); everything else is NFKD + combining
/// class + NFKC from `sag2-core`.
fn fold_latin_accents(text: &str) -> String {
    let mut characters = String::new();
    let mut latin_base = false;
    for character in sag2_core::nfkd(text).chars() {
        if sag2_core::combining_class(character as u32) != 0 {
            if !latin_base {
                characters.push(character);
            }
        } else {
            characters.push(character);
            latin_base = is_latin_name(character as u32);
        }
    }
    sag2_core::nfkc(&characters)
}

/// `"LATIN" in unicodedata.name(cp, "")`, Unicode 15.0.0.
///
/// The exact 51 ranges CPython 3.12.11 returns, generated with
/// `unicodedata.name`.  Symbols whose names spell out a Latin letter (squared
/// CL, negative circled A, tags) belong to the set, which is why it is not a
/// script table.
fn is_latin_name(scalar: u32) -> bool {
    const RANGES: [(u32, u32); 51] = [
        (0x0041, 0x005A),
        (0x0061, 0x007A),
        (0x00C0, 0x00D6),
        (0x00D8, 0x00F6),
        (0x00F8, 0x02AF),
        (0x0363, 0x036F),
        (0x1ABF, 0x1AC0),
        (0x1ACC, 0x1ACE),
        (0x1D00, 0x1D25),
        (0x1D62, 0x1D65),
        (0x1D6B, 0x1D77),
        (0x1D79, 0x1D9A),
        (0x1DCA, 0x1DCA),
        (0x1DD3, 0x1DF4),
        (0x1E00, 0x1EFF),
        (0x2071, 0x2071),
        (0x207F, 0x207F),
        (0x2090, 0x209C),
        (0x2184, 0x2184),
        (0x249C, 0x24E9),
        (0x271D, 0x271F),
        (0x2C2E, 0x2C2E),
        (0x2C5E, 0x2C5E),
        (0x2C60, 0x2C7C),
        (0x2C7E, 0x2C7F),
        (0xA722, 0xA76F),
        (0xA771, 0xA787),
        (0xA78B, 0xA7CA),
        (0xA7D0, 0xA7D1),
        (0xA7D3, 0xA7D3),
        (0xA7D5, 0xA7D9),
        (0xA7F5, 0xA7F7),
        (0xA7FA, 0xA7FF),
        (0xAB30, 0xAB5A),
        (0xAB60, 0xAB64),
        (0xAB66, 0xAB68),
        (0xFB00, 0xFB06),
        (0xFF21, 0xFF3A),
        (0xFF41, 0xFF5A),
        (0x1DF00, 0x1DF1E),
        (0x1DF25, 0x1DF2A),
        (0x1F110, 0x1F12C),
        (0x1F130, 0x1F149),
        (0x1F150, 0x1F169),
        (0x1F170, 0x1F18A),
        (0x1F1A5, 0x1F1A5),
        (0x1F520, 0x1F521),
        (0x1F524, 0x1F524),
        (0x1F546, 0x1F547),
        (0xE0041, 0xE005A),
        (0xE0061, 0xE007A),
    ];
    RANGES
        .binary_search_by(|&(low, high)| {
            if scalar < low {
                std::cmp::Ordering::Greater
            } else if scalar > high {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// The `f64` `statistics::load` reads back for `value`.
///
/// `serde_json`'s float decoder is not correctly rounded for every input: a
/// corpus term can produce an idf whose `py_repr` text decodes one ulp below
/// the computed value, so a query served from the in-memory `f64` would differ
/// from the one served from the stored row.  Re-deriving the value through the
/// same writer/reader pair the row goes through keeps the statistics handed to
/// the caller bit-identical to the parsed row (P-8).
fn stored_float(value: f64) -> f64 {
    serde_json::from_str(&sag2_json::py_repr(value)).unwrap_or(value)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Read one `source_dir` input as UTF-8 and hash its bytes.
///
/// The failure shape is [`BuildIssueReason`] so the caller can either fail the
/// build (`into_build_error`) or record a [`BuildIssue`] and continue.
fn read_source_file(file: &Path) -> Result<(String, String), BuildIssueReason> {
    let bytes = fs::read(file).map_err(BuildIssueReason::Unreadable)?;
    let digest = sha256_hex(&bytes);
    let text = String::from_utf8(bytes).map_err(|_| BuildIssueReason::NotUtf8)?;
    Ok((text, digest))
}

/// The duplicate key of a document: the first 16 bytes of the SHA-256 of its
/// `full_doc` (`"{title}\n{text}"`, the bytes `prepare_row` inserts).  The
/// parts are hashed in place, so the first pass never builds the string.
fn full_doc_digest(title: &str, text: &str) -> [u8; 16] {
    let digest = Sha256::new()
        .chain_update(title.as_bytes())
        .chain_update(b"\n")
        .chain_update(text.as_bytes())
        .finalize();
    digest[..16]
        .try_into()
        .expect("a 16-byte prefix of a 32-byte digest")
}

fn py_strip(text: &str) -> &str {
    text.trim_matches(|character: char| {
        character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
    })
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use sag2_core::Language;

    use super::*;
    use crate::open::{IndexOptions, RebuildPolicy, RUNTIME_VERSIONS};
    use crate::{CorpusIndex, OpenAction, OpenError, QueryOptions};

    const MULTILINGUAL: Profile = Profile::Multilingual {
        language: Language::De,
    };

    fn materialised(chunk_chars: usize) -> IndexOptions {
        IndexOptions {
            chunk_chars,
            index_workers: 1,
            source_dir: None,
            profile: Profile::Sag2ZhV1,
            chunk_profile: ChunkProfile::DEFAULT,
            dictionary_dir: None,
            incremental: false,
            rebuild: RebuildPolicy::Always,
            force: false,
        }
    }

    #[test]
    fn an_opt_in_chunk_profile_reaches_the_built_spans_and_signature() {
        let directory = tempfile::tempdir().expect("temp dir");
        let table = "# Guide\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n| 3 | 4 |\n";
        let corpus = [Document {
            title: "Guide",
            text: table,
            path: Some("guide.md"),
            idx: DocumentIdx::Absent,
        }];
        let mut options = materialised(40);
        let default_path = directory.path().join("default.sqlite");
        build(
            &default_path,
            &corpus,
            "fixture",
            &options,
            &RUNTIME_VERSIONS,
            None,
        )
        .expect("default build");
        options.chunk_profile = ChunkProfile::TABLES;
        let table_path = directory.path().join("table.sqlite");
        build(
            &table_path,
            &corpus,
            "fixture",
            &options,
            &RUNTIME_VERSIONS,
            None,
        )
        .expect("table build");

        let read = |path: &std::path::Path| {
            let db = Connection::open(path).expect("open");
            let signature: String = db
                .query_row("SELECT signature FROM metadata", [], |row| row.get(0))
                .expect("signature");
            let spans: Vec<String> = db
                .prepare("SELECT spans FROM chunks ORDER BY id")
                .expect("prepare")
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("spans");
            (signature, spans)
        };
        let (default_signature, default_spans) = read(&default_path);
        let (table_signature, table_spans) = read(&table_path);
        assert_eq!(default_signature, crate::signature("fixture", 40, None));
        assert_eq!(
            table_signature,
            crate::signature_with("fixture", 40, None, ChunkProfile::TABLES)
        );
        assert_ne!(
            default_spans, table_spans,
            "the table profile must change the stored spans"
        );
        assert!(
            default_signature.contains("\"desktop-sentences-v1\""),
            "{default_signature}"
        );
        assert!(
            table_signature.contains("\"desktop-sentences-v1+tables\""),
            "{table_signature}"
        );
    }

    #[test]
    fn builds_the_python_schema_and_statistics() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [
            Document {
                title: " Anchor ",
                text: "Alice Paul birthplace.",
                path: None,
                idx: DocumentIdx::Absent,
            },
            Document {
                title: "Project Aurora",
                text: "Bob Smith bridge target.",
                path: None,
                idx: DocumentIdx::Text("dsid_1"),
            },
            Document {
                title: "Project Aurora",
                text: "Bob Smith bridge target.",
                path: None,
                idx: DocumentIdx::Text("duplicate"),
            },
        ];
        let (index, outcome) =
            CorpusIndex::open(&path, &corpus, "fixture", materialised(2200)).expect("build");
        assert_eq!(outcome.action, OpenAction::Built);
        assert_eq!(index.statistics().total, 2);
        assert_eq!(index.statistics().document_count, 2);
        assert!(index
            .statistics()
            .title_phrases
            .contains(&vec!["project".to_owned(), "aurora".to_owned()]));
        drop(index);

        let db = Connection::open(&path).expect("reopen");
        let metadata_rows: i64 = db
            .query_row("SELECT COUNT(*) FROM metadata", [], |row| row.get(0))
            .expect("metadata rows");
        assert_eq!(metadata_rows, 1);
        let signature: String = db
            .query_row("SELECT signature FROM metadata", [], |row| row.get(0))
            .expect("signature");
        assert_eq!(signature, crate::signature("fixture", 2200, None));

        let columns: Vec<String> = db
            .prepare("PRAGMA table_info(chunks)")
            .expect("table info")
            .query_map([], |row| row.get(1))
            .expect("columns")
            .collect::<Result<_, _>>()
            .expect("column names");
        assert_eq!(
            columns,
            [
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
        let source_ids: Vec<String> = db
            .prepare("SELECT source_id FROM chunks ORDER BY id")
            .expect("source ids")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("values");
        assert_eq!(source_ids, ["0", "dsid"]);
        let title: String = db
            .query_row("SELECT title FROM chunks WHERE id=1", [], |row| row.get(0))
            .expect("title");
        assert_eq!(title, "Anchor");

        let rust_keys: i64 = db
            .query_row("SELECT COUNT(*) FROM rust_index_metadata", [], |row| {
                row.get(0)
            })
            .expect("rust keys");
        // The reference profile records no `analysis`/`analysis_dict` row, so
        // the default index carries exactly the design §3.3 key set (C1).
        assert_eq!(rust_keys, 10);
        let analysis_row: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM rust_index_metadata WHERE key IN ('analysis','analysis_dict')",
                [],
                |row| row.get(0),
            )
            .expect("analysis rows");
        assert_eq!(analysis_row, 0);
        let fts_sql: String = db
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='chunk_fts'",
                [],
                |row| row.get(0),
            )
            .expect("fts sql");
        assert!(!fts_sql.contains("content=''"));
        let source_tables: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='source_files'",
                [],
                |row| row.get(0),
            )
            .expect("source_files");
        assert_eq!(source_tables, 0);

        let data: String = db
            .query_row("SELECT data FROM index_statistics", [], |row| row.get(0))
            .expect("statistics");
        let data: serde_json::Value = serde_json::from_str(&data).expect("statistics json");
        assert_eq!(data["total"], 2);
        assert_eq!(data["document_count"], 2);
        assert_eq!(data["source_statistics_complete"], false);
        assert_eq!(data["frequencies"]["alice"], 1);
        assert_eq!(data["frequencies"]["target"], 1);
    }

    #[test]
    fn a_duplicate_inserts_nothing_and_still_joins_the_statistics() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        // The third row repeats the second: the same `full_doc` bytes once the
        // title is stripped, though the raw title differs.
        let corpus = [
            Document {
                title: "Anchor",
                text: "Alice Paul birthplace.",
                path: None,
                idx: DocumentIdx::Absent,
            },
            Document {
                title: "Project Aurora",
                text: "Bob Smith bridge target.",
                path: None,
                idx: DocumentIdx::Absent,
            },
            Document {
                title: "  Project Aurora ",
                text: "Bob Smith bridge target.",
                path: None,
                idx: DocumentIdx::Absent,
            },
        ];
        let statistics = build(
            &path,
            &corpus,
            "fixture",
            &materialised(2200),
            &RUNTIME_VERSIONS,
            None,
        )
        .expect("build");

        // It inserts nothing: only the first two rows reach `chunks`, each
        // with its stripped title in `full_doc`.
        assert_eq!(statistics.total, 2);
        let db = Connection::open(&path).expect("open");
        let inserted: Vec<(i64, String)> = db
            .prepare("SELECT document_id, full_doc FROM chunks ORDER BY id")
            .expect("statement")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("values");
        assert_eq!(
            inserted,
            [
                (1, "Anchor\nAlice Paul birthplace.".to_owned()),
                (2, "Project Aurora\nBob Smith bridge target.".to_owned()),
            ]
        );

        // It still joins the statistics: the diversity idf counts it in the
        // corpus size (three rows) and among the rows holding its terms
        // (`target` in two rows, `alice` in one).
        let idf = |rows: f64| 1.0 + (4.0 / (1.0 + rows)).ln();
        assert!((statistics.diversity_idf["alice"] - idf(1.0)).abs() < 1e-12);
        assert!((statistics.diversity_idf["target"] - idf(2.0)).abs() < 1e-12);
    }

    #[test]
    fn the_build_records_the_profile_and_a_mismatch_fails_closed() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "Guide",
            text: "Alice Paul birthplace.",
            path: None,
            idx: DocumentIdx::Absent,
        }];
        let mut options = materialised(2200);
        options.profile = MULTILINGUAL;
        CorpusIndex::open(&path, &corpus, "fixture", options.clone()).expect("build");

        let db = Connection::open(&path).expect("open");
        let recorded: String = db
            .query_row(
                "SELECT value FROM rust_index_metadata WHERE key='analysis'",
                [],
                |row| row.get(0),
            )
            .expect("analysis row");
        drop(db);
        assert_eq!(recorded, MULTILINGUAL.as_str());

        // Same corpus, same signature, other profile: refused, never rebuilt.
        let mut reference = options.clone();
        reference.profile = Profile::Sag2ZhV1;
        reference.rebuild = RebuildPolicy::Strict;
        match CorpusIndex::open(&path, &corpus, "fixture", reference.clone()) {
            Err(OpenError::AnalysisMismatch { index, expected }) => {
                assert_eq!(index.as_deref(), Some(MULTILINGUAL.as_str()));
                assert_eq!(expected, Profile::Sag2ZhV1);
            }
            other => panic!("the reader must refuse, got {other:?}"),
        }

        // The read-only path refuses it too.
        let signature = crate::signature("fixture", 2200, None);
        assert!(matches!(
            crate::open_readonly(
                &path,
                &signature,
                Profile::Sag2ZhV1,
                QueryOptions::default()
            ),
            Err(OpenError::AnalysisMismatch { .. })
        ));
        assert!(
            crate::open_readonly(&path, &signature, MULTILINGUAL, QueryOptions::default()).is_ok()
        );

        // A row without the key predates profiles and reads as Sag2ZhV1.
        let db = Connection::open(&path).expect("open");
        db.execute("DELETE FROM rust_index_metadata WHERE key='analysis'", [])
            .expect("drop the analysis row");
        drop(db);
        let (_, outcome) = CorpusIndex::open(&path, &corpus, "fixture", reference)
            .expect("a legacy row opens as the reference profile");
        assert_eq!(outcome.action, OpenAction::Reused);
    }

    #[test]
    fn a_multilingual_build_records_only_the_provenance_it_carries() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "Markt",
            text: "Der Markt öffnet früh am Morgen.",
            path: None,
            idx: DocumentIdx::Absent,
        }];
        let mut options = materialised(2200);
        options.profile = MULTILINGUAL;
        CorpusIndex::open(&path, &corpus, "fixture", options).expect("build");

        let db = Connection::open(&path).expect("open");
        let keys: Vec<String> = db
            .prepare("SELECT key FROM rust_index_metadata ORDER BY key")
            .expect("statement")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("keys");
        // The ten design keys plus `analysis` and `analysis_version`; a
        // dictionary-free profile must not record `analysis_dict = none`,
        // because an absent row already reads as `none` (C1).
        assert_eq!(keys.len(), 12, "{keys:?}");
        assert!(keys.contains(&"analysis".to_owned()));
        assert!(!keys.contains(&"analysis_dict".to_owned()));
        let analysis: String = db
            .query_row(
                "SELECT value FROM rust_index_metadata WHERE key='analysis'",
                [],
                |row| row.get(0),
            )
            .expect("analysis row");
        assert_eq!(analysis, "multilingual-v1-de");
        let version: String = db
            .query_row(
                "SELECT value FROM rust_index_metadata WHERE key='analysis_version'",
                [],
                |row| row.get(0),
            )
            .expect("analysis_version row");
        assert_eq!(version, crate::open::MULTILINGUAL_VERSION);
    }

    #[test]
    fn a_multilingual_index_from_another_pipeline_is_rebuilt() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "Markt",
            text: "Der Markt öffnet früh am Morgen.",
            path: None,
            idx: DocumentIdx::Absent,
        }];
        let mut options = materialised(2200);
        options.profile = MULTILINGUAL;
        CorpusIndex::open(&path, &corpus, "fixture", options.clone()).expect("build");

        // Simulate an index built by another multilingual pipeline revision:
        // the nine design keys still match, only `analysis_version` moved.
        let db = Connection::open(&path).expect("open");
        db.execute(
            "UPDATE rust_index_metadata SET value='ml-0' WHERE key='analysis_version'",
            [],
        )
        .expect("stale the version row");
        drop(db);

        options.rebuild = RebuildPolicy::Strict;
        match CorpusIndex::open(&path, &corpus, "fixture", options.clone())
            .expect_err("a stale pipeline revision must not be reused")
        {
            OpenError::AnalysisVersion { index, runtime } => {
                assert_eq!(index.as_deref(), Some("ml-0"));
                assert_eq!(runtime, crate::open::MULTILINGUAL_VERSION);
            }
            other => panic!("unexpected {other}"),
        }

        // A corpus-change rebuild replaces the token stream and records this
        // build's revision again.
        options.rebuild = RebuildPolicy::OnCorpusChange;
        let (_, outcome) = CorpusIndex::open(&path, &corpus, "fixture", options).expect("rebuild");
        assert_eq!(
            outcome.rebuilt,
            Some(crate::open::RebuildReason::AnalysisVersionChanged)
        );
        let db = Connection::open(&path).expect("open");
        let version: String = db
            .query_row(
                "SELECT value FROM rust_index_metadata WHERE key='analysis_version'",
                [],
                |row| row.get(0),
            )
            .expect("analysis_version row");
        assert_eq!(version, crate::open::MULTILINGUAL_VERSION);
    }

    #[test]
    fn a_multilingual_index_without_the_version_row_is_rebuilt() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "Markt",
            text: "Der Markt öffnet früh am Morgen.",
            path: None,
            idx: DocumentIdx::Absent,
        }];
        let mut options = materialised(2200);
        options.profile = MULTILINGUAL;
        CorpusIndex::open(&path, &corpus, "fixture", options.clone()).expect("build");

        // An index from before the pipeline was versioned records no row.
        Connection::open(&path)
            .expect("open")
            .execute(
                "DELETE FROM rust_index_metadata WHERE key='analysis_version'",
                [],
            )
            .expect("drop the version row");

        options.rebuild = RebuildPolicy::Strict;
        match CorpusIndex::open(&path, &corpus, "fixture", options.clone())
            .expect_err("an unversioned multilingual index is stale")
        {
            OpenError::AnalysisVersion { index, .. } => assert_eq!(index, None),
            other => panic!("unexpected {other}"),
        }
        options.rebuild = RebuildPolicy::OnCorpusChange;
        let (_, outcome) = CorpusIndex::open(&path, &corpus, "fixture", options).expect("rebuild");
        assert_eq!(
            outcome.rebuilt,
            Some(crate::open::RebuildReason::AnalysisVersionChanged)
        );
    }

    #[test]
    fn builds_a_source_dir_index_with_contentless_fts() {
        let directory = tempfile::tempdir().expect("temp dir");
        let file = directory.path().join("dsid_1__Guide.md");
        let source = "# 发布指南\n## 生产环境\n授权规则必须完整保留。";
        fs::write(&file, source).expect("write source");
        let corpus = [Document {
            title: "Guide",
            text: "ignored",
            path: Some("dsid_1__Guide.md"),
            idx: DocumentIdx::Text("dsid_1"),
        }];
        let path = directory.path().join("index.sqlite");
        let options = IndexOptions {
            chunk_chars: 512,
            index_workers: 1,
            source_dir: Some(directory.path().to_owned()),
            profile: Profile::Sag2ZhV1,
            chunk_profile: ChunkProfile::DEFAULT,
            dictionary_dir: None,
            incremental: false,
            rebuild: RebuildPolicy::Always,
            force: false,
        };
        build(&path, &corpus, "fixture", &options, &RUNTIME_VERSIONS, None).expect("build");

        let db = Connection::open(&path).expect("open");
        let fts_sql: String = db
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='chunk_fts'",
                [],
                |row| row.get(0),
            )
            .expect("fts sql");
        assert!(fts_sql.contains("content=''"));
        let (start, end): (i64, i64) = db
            .query_row("SELECT start_char, end_char FROM chunks", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("ranges");
        assert_eq!(start, 15);
        assert_eq!(end as usize, source.chars().count());
        let (relative, digest): (String, String) = db
            .query_row("SELECT path, sha256 FROM source_files", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("source_files");
        assert_eq!(relative, "dsid_1__Guide.md");
        assert_eq!(digest, sha256_hex(source.as_bytes()));
        let data: String = db
            .query_row("SELECT data FROM index_statistics", [], |row| row.get(0))
            .expect("statistics");
        let data: serde_json::Value = serde_json::from_str(&data).expect("statistics json");
        assert_eq!(data["source_statistics_complete"], true);
        let signature: String = db
            .query_row("SELECT signature FROM metadata", [], |row| row.get(0))
            .expect("signature");
        assert_eq!(
            signature,
            crate::signature("fixture", 512, options.source_dir.as_deref())
        );
    }

    #[test]
    fn a_contentless_duplicate_leaves_no_source_file_chunk_or_statistics() {
        let directory = tempfile::tempdir().expect("temp dir");
        let first = "# Guide\n\nAlice Paul birthplace.";
        let second = "# Manual\n\nBob Smith bridge target.";
        fs::write(directory.path().join("dsid_1__Guide.md"), first).expect("write source");
        fs::write(directory.path().join("dsid_2__Manual.md"), second).expect("write source");
        fs::write(directory.path().join("dsid_3__Guide.md"), first).expect("write source");
        // The third row repeats the first — the same stripped title over the
        // same file bytes — under another path and `idx`.  Its caller text is
        // the stripped title, not the file's text: a contentless build keys
        // duplicates on the file it reads, so the row is a duplicate all the
        // same, and a key taken from the caller's text would index it.
        let corpus = [
            Document {
                title: "Guide",
                text: "ignored",
                path: Some("dsid_1__Guide.md"),
                idx: DocumentIdx::Text("dsid_1"),
            },
            Document {
                title: "Manual",
                text: "ignored",
                path: Some("dsid_2__Manual.md"),
                idx: DocumentIdx::Text("dsid_2"),
            },
            Document {
                title: "  Guide ",
                text: "Guide",
                path: Some("dsid_3__Guide.md"),
                idx: DocumentIdx::Text("dsid_3"),
            },
        ];
        let path = directory.path().join("index.sqlite");
        let options = IndexOptions {
            chunk_chars: 512,
            index_workers: 1,
            source_dir: Some(directory.path().to_owned()),
            profile: Profile::Sag2ZhV1,
            chunk_profile: ChunkProfile::DEFAULT,
            dictionary_dir: None,
            incremental: false,
            rebuild: RebuildPolicy::Always,
            force: false,
        };
        let statistics =
            build(&path, &corpus, "fixture", &options, &RUNTIME_VERSIONS, None).expect("build");

        // The index holds the two distinct documents only: the duplicate
        // leaves no chunk and no `source_files` row, and its gap stays.
        assert_eq!(statistics.total, 2);
        assert_eq!(statistics.document_count, 2);
        let db = Connection::open(&path).expect("open");
        let chunks: Vec<(i64, String)> = db
            .prepare("SELECT document_id, source_id FROM chunks ORDER BY id")
            .expect("statement")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("values");
        assert_eq!(chunks, [(1, "dsid".to_owned()), (2, "dsid".to_owned())]);
        let sources: Vec<(i64, String, String)> = db
            .prepare("SELECT document_id, path, sha256 FROM source_files ORDER BY document_id")
            .expect("statement")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("values");
        assert_eq!(
            sources,
            [
                (
                    1,
                    "dsid_1__Guide.md".to_owned(),
                    sha256_hex(first.as_bytes())
                ),
                (
                    2,
                    "dsid_2__Manual.md".to_owned(),
                    sha256_hex(second.as_bytes())
                ),
            ]
        );

        // The statistics cover the deduplicated corpus too: two rows, so a
        // term of one of them has idf 1 + ln(3/2), not 1 + ln(4/3).
        let idf = |rows: f64| 1.0 + (3.0 / (1.0 + rows)).ln();
        assert!((statistics.diversity_idf["alice"] - idf(1.0)).abs() < 1e-12);
    }

    #[test]
    fn index_workers_do_not_change_the_built_rows() {
        let directory = tempfile::tempdir().expect("temp dir");
        // Distinct rows, so the dedup path stays out of the way.
        let texts: Vec<String> = (0..12)
            .map(|position| {
                format!(
                    "# Heading\n\nThe gate compares every row (document {position}).\n\n\
                     ## Second\n\nIt also compares the index."
                )
            })
            .collect();
        let corpus: Vec<Document> = texts
            .iter()
            .map(|text| Document {
                title: "Guide",
                text,
                path: None,
                idx: DocumentIdx::Absent,
            })
            .collect();
        let mut snapshots = Vec::new();
        for workers in [1_usize, 4] {
            let path = directory.path().join(format!("w{workers}.sqlite"));
            let options = IndexOptions {
                chunk_chars: 512,
                index_workers: workers,
                source_dir: None,
                profile: Profile::Sag2ZhV1,
                chunk_profile: ChunkProfile::DEFAULT,
                dictionary_dir: None,
                incremental: false,
                rebuild: RebuildPolicy::Always,
                force: false,
            };
            build(&path, &corpus, "fixture", &options, &RUNTIME_VERSIONS, None).expect("build");
            let db = Connection::open(&path).expect("open");
            let chunks: Vec<(i64, i64, String, String, String, i64)> = db
                .prepare("SELECT id,document_id,title,heading,content,characters FROM chunks ORDER BY id")
                .expect("prepare")
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows");
            let fts: Vec<(i64, String, String, String)> = db
                .prepare("SELECT rowid,title,heading,body FROM chunk_fts ORDER BY rowid")
                .expect("prepare")
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("rows");
            let statistics: String = db
                .query_row("SELECT data FROM index_statistics", [], |row| row.get(0))
                .expect("statistics");
            snapshots.push((chunks, fts, statistics));
        }
        assert_eq!(snapshots[0], snapshots[1]);
    }

    /// The build connection waits for a concurrent writer instead of failing
    /// the first colliding statement with `SQLITE_BUSY`.
    ///
    /// A second connection holds `EXCLUSIVE` for 400 ms; the build's first
    /// schema read blocks on it and must still succeed.  Without
    /// `busy_timeout` the read reports `database is locked` immediately.
    #[test]
    fn a_contended_build_waits_for_the_write_lock() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "Anchor",
            text: "the anchor document",
            path: None,
            idx: DocumentIdx::Absent,
        }];
        let options = materialised(512);
        build(&path, &corpus, "fixture", &options, &RUNTIME_VERSIONS, None).expect("seed build");

        let (ready_sender, ready) = std::sync::mpsc::channel();
        let locked = path.clone();
        let holder = std::thread::spawn(move || {
            let db = Connection::open(&locked).expect("holder opens");
            db.busy_timeout(Duration::from_secs(5))
                .expect("holder timeout");
            db.execute_batch("BEGIN EXCLUSIVE").expect("holder locks");
            ready_sender.send(()).expect("holder ready");
            std::thread::sleep(Duration::from_millis(400));
            db.execute_batch("COMMIT").expect("holder commits");
        });
        ready.recv().expect("the holder acquired the lock");

        let started = std::time::Instant::now();
        build(&path, &corpus, "fixture", &options, &RUNTIME_VERSIONS, None)
            .expect("a contended build waits for the lock instead of failing with SQLITE_BUSY");
        let waited = started.elapsed();
        holder.join().expect("holder thread");
        assert!(
            waited >= Duration::from_millis(100),
            "the build returned in {waited:?} and never waited for the lock"
        );
    }

    #[test]
    fn build_with_reports_monotonic_progress() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let texts: Vec<String> = (0..PREPARE_BATCH_DOCUMENTS + 2)
            .map(|position| format!("progress document {position}"))
            .collect();
        let corpus: Vec<Document> = texts
            .iter()
            .map(|text| Document {
                title: "Guide",
                text,
                path: None,
                idx: DocumentIdx::Absent,
            })
            .collect();
        let mut events = Vec::new();
        let statistics = build_with(
            &path,
            &corpus,
            "fixture",
            &materialised(512),
            &RUNTIME_VERSIONS,
            None,
            BuildControl {
                handle: None,
                progress: &mut |progress| events.push(progress),
            },
        )
        .expect("build");

        assert_eq!(
            events.first().map(|event| event.stage),
            Some(BuildStage::Preparing)
        );
        assert_eq!(
            events.last().map(|event| event.stage),
            Some(BuildStage::Committed)
        );
        assert!(
            events.windows(2).all(|pair| {
                pair[0].stage <= pair[1].stage
                    && pair[0].documents_done <= pair[1].documents_done
                    && pair[0].chunks_done <= pair[1].chunks_done
            }),
            "progress went backwards: {events:?}"
        );
        let committed = events.last().copied().expect("a committed event");
        assert_eq!(committed.documents_total, corpus.len());
        assert_eq!(committed.documents_done, corpus.len());
        assert_eq!(committed.chunks_done as i64, statistics.total);
        assert_eq!(
            events
                .iter()
                .filter(|event| event.stage == BuildStage::Inserting)
                .count(),
            2,
            "a {} row corpus must report two insert batches",
            corpus.len()
        );
    }

    #[test]
    fn a_cancelled_build_rolls_back_and_keeps_the_previous_index() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let seed = [Document {
            title: "Anchor",
            text: "the anchor document",
            path: None,
            idx: DocumentIdx::Absent,
        }];
        let statistics = build(
            &path,
            &seed,
            "fixture",
            &materialised(512),
            &RUNTIME_VERSIONS,
            None,
        )
        .expect("seed build");
        let before_signature: String = Connection::open(&path)
            .expect("open the seed")
            .query_row("SELECT signature FROM metadata", [], |row| row.get(0))
            .expect("seed signature");

        let handle = std::sync::Arc::new(BuildHandle::new());
        let worker_handle = std::sync::Arc::clone(&handle);
        let gate = std::sync::Arc::clone(&handle);
        let (sender, events) = std::sync::mpsc::channel();
        let build_path = path.clone();
        let worker = std::thread::spawn(move || {
            let texts: Vec<String> = (0..4)
                .map(|position| format!("rebuild document {position}"))
                .collect();
            let corpus: Vec<Document> = texts
                .iter()
                .map(|text| Document {
                    title: "Guide",
                    text,
                    path: None,
                    idx: DocumentIdx::Absent,
                })
                .collect();
            let mut report = |progress: BuildProgress| {
                sender.send(progress).expect("progress receiver");
                if progress.stage == BuildStage::Inserting {
                    while !gate.is_cancelled() {
                        std::thread::yield_now();
                    }
                }
            };
            build_with(
                &build_path,
                &corpus,
                "fixture",
                &materialised(512),
                &RUNTIME_VERSIONS,
                None,
                BuildControl {
                    handle: Some(worker_handle.as_ref()),
                    progress: &mut report,
                },
            )
        });

        assert_eq!(
            events
                .recv_timeout(Duration::from_secs(5))
                .expect("preparing event")
                .stage,
            BuildStage::Preparing
        );
        assert_eq!(
            events
                .recv_timeout(Duration::from_secs(5))
                .expect("inserting event")
                .stage,
            BuildStage::Inserting
        );
        handle.cancel();
        let result = worker.join().expect("build thread");
        assert!(
            matches!(result, Err(BuildError::Cancelled)),
            "expected a cancellation, got {result:?}"
        );

        let db = Connection::open(&path).expect("reopen after the cancelled rebuild");
        let chunks: i64 = db
            .query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0))
            .expect("chunk count");
        assert_eq!(
            chunks, statistics.total,
            "the rollback must keep the seed rows"
        );
        let after_signature: String = db
            .query_row("SELECT signature FROM metadata", [], |row| row.get(0))
            .expect("signature");
        assert_eq!(
            after_signature, before_signature,
            "the rollback must keep the seed signature"
        );
    }

    #[test]
    fn build_with_pauses_and_resumes_at_a_checkpoint() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let handle = std::sync::Arc::new(BuildHandle::new());
        let worker_handle = std::sync::Arc::clone(&handle);
        let pause_handle = std::sync::Arc::clone(&handle);
        let (sender, events) = std::sync::mpsc::channel();
        let build_path = path.clone();
        let worker = std::thread::spawn(move || {
            let texts: Vec<String> = (0..4)
                .map(|position| format!("paused document {position}"))
                .collect();
            let corpus: Vec<Document> = texts
                .iter()
                .map(|text| Document {
                    title: "Guide",
                    text,
                    path: None,
                    idx: DocumentIdx::Absent,
                })
                .collect();
            // Pause at the event the loop-top checkpoint follows, so the build
            // deterministically blocks there instead of racing the caller.
            let mut report = |progress: BuildProgress| {
                if progress.stage == BuildStage::Preparing {
                    pause_handle.pause();
                }
                sender.send(progress).expect("progress receiver");
            };
            build_with(
                &build_path,
                &corpus,
                "fixture",
                &materialised(512),
                &RUNTIME_VERSIONS,
                None,
                BuildControl {
                    handle: Some(worker_handle.as_ref()),
                    progress: &mut report,
                },
            )
        });

        assert_eq!(
            events
                .recv_timeout(Duration::from_secs(5))
                .expect("preparing event")
                .stage,
            BuildStage::Preparing
        );
        assert!(
            matches!(
                events.recv_timeout(Duration::from_millis(200)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "a paused build must not advance past its checkpoint"
        );
        handle.resume();
        worker
            .join()
            .expect("build thread")
            .expect("the resumed build commits");
        let remaining: Vec<BuildProgress> = events.iter().collect();
        assert_eq!(
            remaining.last().map(|event| event.stage),
            Some(BuildStage::Committed)
        );
    }

    #[test]
    fn a_corpus_spanning_batches_keeps_row_and_document_order() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        // More than one prepare batch, so the seams between batches are in
        // play: every chunk id stays sequential and every document keeps its
        // corpus position as `document_id`, with no gap or reordering at a
        // batch boundary.
        let total = PREPARE_BATCH_DOCUMENTS + 8;
        let texts: Vec<String> = (0..total)
            .map(|position| {
                format!(
                    "# Heading\n\nBatch seam document {position}.\n\n\
                     ## Second\n\nIt keeps its corpus position."
                )
            })
            .collect();
        let corpus: Vec<Document> = texts
            .iter()
            .map(|text| Document {
                title: "Guide",
                text,
                path: None,
                idx: DocumentIdx::Absent,
            })
            .collect();
        let statistics = build(
            &path,
            &corpus,
            "fixture",
            &materialised(512),
            &RUNTIME_VERSIONS,
            None,
        )
        .expect("build");
        assert_eq!(statistics.document_count, total as i64);
        let db = Connection::open(&path).expect("open");
        let rows: Vec<(i64, i64)> = db
            .prepare("SELECT id, document_id FROM chunks ORDER BY id")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        let ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, (1..=statistics.total).collect::<Vec<_>>());
        let document_ids: Vec<i64> = rows.iter().map(|(_, document_id)| *document_id).collect();
        assert!(document_ids.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(document_ids.first(), Some(&1));
        assert_eq!(document_ids.last(), Some(&(total as i64)));
        assert_eq!(
            document_ids.iter().copied().collect::<BTreeSet<_>>().len(),
            total
        );
    }

    #[test]
    fn empty_path_chunks_like_an_absent_path() {
        // `chunking.py:67` is `Path(path) if path else Path("document.md")`,
        // so a row whose `path` is `""` takes the markdown branch.  The
        // differential harness found the port reading it as plain text.
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "doc",
            text: "# heading\n\nbody",
            path: Some(""),
            idx: DocumentIdx::Absent,
        }];
        let (index, _) =
            CorpusIndex::open(&path, &corpus, "fixture", materialised(2200)).expect("build");
        drop(index);
        let db = Connection::open(&path).expect("reopen");
        let rows: Vec<(String, String)> = db
            .prepare("SELECT heading, content FROM chunks ORDER BY id")
            .expect("statement")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("values");
        assert_eq!(rows, [("heading".to_owned(), "body".to_owned())]);
    }

    #[test]
    fn folds_latin_accents_but_keeps_non_latin_marks() {
        assert_eq!(fold_latin_accents("zürich"), "zurich");
        assert_eq!(fold_latin_accents("Ångström"), "Angstrom");
        assert_eq!(fold_latin_accents("ΐ"), "ΐ");
        assert_eq!(fold_latin_accents("が"), "が");
        assert!(is_latin_name('A' as u32));
        assert!(is_latin_name('é' as u32));
        assert!(!is_latin_name('Ω' as u32));
    }

    /// A WAL header announcing `page_size`, then zeros to one page: a `-wal`
    /// whose page size is not the index's.
    fn write_wal_header(wal: &Path, page_size: u32) {
        let mut bytes = Vec::new();
        for word in [0x377f_0682_u32, 3007000, page_size] {
            bytes.extend_from_slice(&word.to_be_bytes());
        }
        bytes.resize(32 + page_size as usize, 0);
        fs::write(wal, bytes).expect("write the -wal");
    }

    #[test]
    fn build_refuses_a_write_ahead_log_target_and_leaves_it_unchanged() {
        let directory = tempfile::tempdir().expect("temp dir");
        let corpus = [Document {
            title: "Anchor",
            text: "Alice Paul birthplace.",
            path: None,
            idx: DocumentIdx::Absent,
        }];
        let clean = directory.path().join("clean.sqlite");
        super::build(
            &clean,
            &corpus,
            "fixture",
            &materialised(2200),
            &RUNTIME_VERSIONS,
            None,
        )
        .expect("the first build");

        // A target whose header declares WAL mode.
        let mode = directory.path().join("mode.sqlite");
        fs::copy(&clean, &mode).expect("copy the index");
        {
            let db = Connection::open(&mode).expect("open read-write");
            let journal: String = db
                .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
                .expect("switch the copy to WAL");
            assert_eq!(journal, "wal");
        }
        let header = fs::read(&mode).expect("read the copy")[..20].to_vec();
        assert_eq!(&header[18..20], &[2, 2], "the copy is in WAL mode");
        let wal_of = |path: &Path| {
            let mut name = path.as_os_str().to_os_string();
            name.push("-wal");
            PathBuf::from(name)
        };
        assert!(
            !wal_of(&mode).exists(),
            "the last connection checkpointed the copy's WAL away"
        );
        let before = fs::read(&mode).expect("read the copy");
        match super::build(
            &mode,
            &corpus,
            "fixture",
            &materialised(2200),
            &RUNTIME_VERSIONS,
            None,
        ) {
            Err(BuildError::WalMode { path }) => assert_eq!(path, mode),
            other => panic!("a WAL-mode target is refused, got {:?}", other.map(|_| ())),
        }
        assert_eq!(fs::read(&mode).expect("read the copy"), before);

        // A rollback-journal target with a `-wal` beside it.
        let beside = directory.path().join("beside.sqlite");
        fs::copy(&clean, &beside).expect("copy the index");
        write_wal_header(&wal_of(&beside), 1024);
        let before = fs::read(&beside).expect("read the copy");
        let wal_before = fs::read(wal_of(&beside)).expect("read the -wal");
        match super::build(
            &beside,
            &corpus,
            "fixture",
            &materialised(2200),
            &RUNTIME_VERSIONS,
            None,
        ) {
            Err(BuildError::WalBeside { path, wal }) => {
                assert_eq!(path, beside);
                assert_eq!(wal, wal_of(&beside));
            }
            other => panic!(
                "a `-wal` beside the target is refused, got {:?}",
                other.map(|_| ())
            ),
        }
        assert_eq!(fs::read(&beside).expect("read the copy"), before);
        assert_eq!(
            fs::read(wal_of(&beside)).expect("read the -wal"),
            wal_before
        );
    }

    /// The opt-in per-file isolation: two readable inputs and one non-UTF-8
    /// input produce a committed index of the two, one typed issue, and the
    /// skipped row's position as a gap.  The fail-fast build still refuses the
    /// same corpus, so the default path is unchanged.
    #[test]
    fn a_tolerant_build_skips_undecodable_inputs_and_reports_them() {
        let directory = tempfile::tempdir().expect("temp dir");
        let source = directory.path().join("source");
        fs::create_dir_all(&source).expect("source directory");
        fs::write(source.join("a.md"), "alpha beta\n").expect("write a");
        fs::write(source.join("bad.md"), [0xff, 0xfe]).expect("write the undecodable file");
        fs::write(source.join("z.md"), "gamma delta\n").expect("write z");
        let corpus = [
            Document {
                title: "A",
                text: "ignored",
                path: Some("a.md"),
                idx: DocumentIdx::Absent,
            },
            Document {
                title: "Bad",
                text: "ignored",
                path: Some("bad.md"),
                idx: DocumentIdx::Absent,
            },
            Document {
                title: "Z",
                text: "ignored",
                path: Some("z.md"),
                idx: DocumentIdx::Absent,
            },
        ];
        let mut options = materialised(512);
        options.source_dir = Some(source.clone());

        let default_path = directory.path().join("default.sqlite");
        match build(
            &default_path,
            &corpus,
            "fixture",
            &options,
            &RUNTIME_VERSIONS,
            None,
        ) {
            Err(BuildError::NotUtf8 { path }) => assert_eq!(path, source.join("bad.md")),
            other => panic!(
                "the default build fails on the undecodable file, got {:?}",
                other.map(|_| ())
            ),
        }

        let path = directory.path().join("tolerant.sqlite");
        let report = build_tolerant(&path, &corpus, "fixture", &options, &RUNTIME_VERSIONS, None)
            .expect("the tolerant build commits the readable files");
        assert_eq!(report.statistics.total, 2);
        assert_eq!(report.statistics.document_count, 2);
        assert_eq!(report.issues.len(), 1);
        assert_eq!(report.issues[0].path, Path::new("bad.md"));
        assert!(matches!(report.issues[0].reason, BuildIssueReason::NotUtf8));

        let db = Connection::open(&path).expect("open");
        let document_ids: Vec<i64> = db
            .prepare("SELECT document_id FROM chunks ORDER BY id")
            .expect("statement")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("values");
        // The skipped row was position 1, so `z.md` keeps `document_id` 3.
        assert_eq!(document_ids, [1, 3]);
        let sources: Vec<String> = db
            .prepare("SELECT path FROM source_files ORDER BY document_id")
            .expect("statement")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("values");
        assert_eq!(sources, ["a.md", "z.md"]);
    }

    /// A missing file is the I/O-reason variant, and the report is sorted by
    /// path rather than by corpus position.
    #[test]
    fn a_tolerant_build_sorts_its_issues_by_path() {
        let directory = tempfile::tempdir().expect("temp dir");
        let source = directory.path().join("source");
        fs::create_dir_all(&source).expect("source directory");
        fs::write(source.join("a-bad.md"), [0xff]).expect("write the undecodable file");
        fs::write(source.join("good.md"), "the only indexed document\n").expect("write good");
        // Corpus order: the missing file, the undecodable file, the good one.
        let corpus = [
            Document {
                title: "Missing",
                text: "ignored",
                path: Some("z-missing.md"),
                idx: DocumentIdx::Absent,
            },
            Document {
                title: "Bad",
                text: "ignored",
                path: Some("a-bad.md"),
                idx: DocumentIdx::Absent,
            },
            Document {
                title: "Good",
                text: "ignored",
                path: Some("good.md"),
                idx: DocumentIdx::Absent,
            },
        ];
        let mut options = materialised(512);
        options.source_dir = Some(source);
        let path = directory.path().join("index.sqlite");
        let report = build_tolerant(&path, &corpus, "fixture", &options, &RUNTIME_VERSIONS, None)
            .expect("the tolerant build commits the readable file");

        assert_eq!(report.statistics.total, 1);
        let issues: Vec<(&Path, &BuildIssueReason)> = report
            .issues
            .iter()
            .map(|issue| (issue.path.as_path(), &issue.reason))
            .collect();
        assert_eq!(
            issues.iter().map(|(path, _)| *path).collect::<Vec<_>>(),
            [Path::new("a-bad.md"), Path::new("z-missing.md")]
        );
        assert!(matches!(issues[0].1, BuildIssueReason::NotUtf8));
        assert!(matches!(issues[1].1, BuildIssueReason::Unreadable(_)));
        let db = Connection::open(&path).expect("open");
        let document_id: i64 = db
            .query_row("SELECT document_id FROM chunks", [], |row| row.get(0))
            .expect("the single chunk");
        assert_eq!(document_id, 3);
    }
}
