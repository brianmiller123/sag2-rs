//! [`OpenError`], the vocabulary of a refused open, and its trait implementations.

use std::path::PathBuf;

use sag2_core::{analysis::REMOVED_MULTILINGUAL_V1, AnalysisError, Language, Profile};

use crate::build::BuildError;
use crate::statistics::StatisticsError;

use super::forensics::{wal_beside_message, wal_mode_message};

/// A refused open.
///
/// This enum is `#[non_exhaustive]`: a new variant is not a breaking change, so
/// downstream matches must carry a wildcard arm (`other => …`).
#[derive(Debug)]
#[non_exhaustive]
pub enum OpenError {
    /// The index file does not exist.
    MissingDatabase(PathBuf),
    /// The path exists but is a directory; an index is a file.
    ///
    /// Diagnosed before SQLite sees the path, whose own error for a directory
    /// is the opaque `disk I/O error`.  The path is kept so a library caller
    /// can name it; [`Display`](std::fmt::Display) reports the OS cause.
    Directory(PathBuf),
    /// The path exists but is neither a regular file nor a directory: a FIFO,
    /// a socket, or a device.
    ///
    /// Diagnosed before SQLite sees the path, from the entry itself
    /// ([`symlink_metadata`](std::fs::symlink_metadata)), so a symbolic link
    /// is refused too.  A FIFO with no writer blocks an `open` for ever, and
    /// the others are no database; the path is kept so a library caller can
    /// name it.
    NotARegularFile(PathBuf),
    /// The database has no `metadata` row, so its provenance is unknown.
    MissingSignature,
    /// The stored signature is not the one this corpus produces.
    SignatureMismatch {
        /// The signature the corpus produces.
        expected: String,
        /// The signature stored in the file.
        found: String,
    },
    /// `metadata.signature` is for another corpus.
    IndexSignatureMismatch {
        /// The signature component that differs.
        field: &'static str,
    },
    /// `chunks`/`chunk_fts` exist without a `metadata` row (design §3.4, divergence D1).
    ForeignDatabase,
    /// `format_version` is not [`FORMAT_VERSION`](crate::FORMAT_VERSION); never rebuilt.
    UnsupportedIndexVersion {
        /// The version found in the file.
        found: i64,
        /// The version this build reads and writes.
        supported: i64,
    },
    /// `rust_index_metadata` exists without the key.
    MissingVersionKey(&'static str),
    /// A version key does not match the running build; never rebuilt.
    IncompatibleIndex {
        /// The provenance key that differs.
        field: &'static str,
        /// The value stored in the index.
        index: String,
        /// The value this build certifies.
        runtime: String,
    },
    /// A multilingual index does not record the pipeline revision that produced
    /// its tokens, or records another one.
    ///
    /// The nine design version keys are identical across pipeline revisions, so
    /// they cannot tell two token streams apart.  An index from before the key
    /// existed is stale by definition; under a rebuild policy it is rebuilt,
    /// and a read-only open reports this error.
    AnalysisVersion {
        /// The recorded revision; `None` when the key is absent.
        index: Option<String>,
        /// The revision this build writes.
        runtime: &'static str,
    },
    /// `rust_index_metadata.analysis` names another analysis profile; never
    /// rebuilt, because rebuilding under the requested profile would hide the
    /// mismatch.
    AnalysisMismatch {
        /// The recorded profile; `None` for an index that predates the key
        /// (implicitly [`Profile::Sag2ZhV1`], the reference pipeline).
        index: Option<String>,
        /// The profile the caller asked for.
        expected: Profile,
    },
    /// The `chunks` schema is the `source_dir` (contentless) variant, which
    /// rebuilds chunk text from the source tree, and the caller supplied no
    /// source directory.
    ///
    /// The reference cannot read such an index either: `CorpusIndex` requires
    /// `source_dir` to construct one (`sag2.py:533-549`).  Pass the tree the
    /// index was built against ([`QueryOptions::source_dir`](crate::QueryOptions::source_dir),
    /// `--source-dir` on the CLI); a materialised index ignores it.
    SourceDirRequired,
    /// The caller supplied no corpus, so a build decision is refused.
    BuildUnavailable,
    /// `rust_index_metadata.analysis` names a profile this build cannot parse,
    /// so the file cannot be opened as what it records.
    UnknownAnalysisProfile {
        /// The stored value.
        value: String,
    },
    /// A sibling `<path>-journal` is a live SQLite rollback journal: the file
    /// holds an interrupted transaction, and only a write-capable open can
    /// roll it back.  Reading it is refused rather than attempted; a rebuild
    /// policy replaces the artifact, and
    /// [`RebuildPolicy::Strict`](crate::RebuildPolicy::Strict) never writes.
    HotJournal {
        /// The journal file that holds the interrupted transaction.
        journal: PathBuf,
    },
    /// A sibling `<path>-wal` sits beside a rollback-journal database: a pair
    /// SQLite 3.50.2 must not open (CVE-2026-119375).
    ///
    /// SQLite reads the file as a WAL-mode database as soon as the `-wal`
    /// exists, whatever the database header says, and a WAL whose page size
    /// differs from the database's makes it hand out the unread tail of a
    /// page buffer as page content.  This build writes rollback-journal
    /// indexes and never a `-wal` file, so an index with one beside it came
    /// from someone else; it is refused before SQLite sees either file, and
    /// `wal` names the entry to delete.
    WalBeside {
        /// The refused database.
        path: PathBuf,
        /// The `<path>-wal` beside it.
        wal: PathBuf,
    },
    /// The database header declares WAL mode: byte 18 or byte 19 is 2.
    ///
    /// A read-only open of such a file creates a `-wal` and a `-shm` beside
    /// it and then reads through the `-wal` under the rule described at
    /// [`OpenError::WalBeside`], so the file is refused before SQLite sees
    /// it.  This is reported before `WalBeside` when both hold: then the
    /// `-wal` beside the file may hold committed transactions, and deleting
    /// it would lose them.  The builder cannot rebuild over this file
    /// either; the index is built again elsewhere.
    WalMode {
        /// The refused database.
        path: PathBuf,
    },
    /// The file is a SQLite database this build does not own.
    ///
    /// Building there would create the sag2 tables inside someone else's file
    /// and replace a same-shaped `metadata` row, so
    /// [`CorpusIndex::open`](crate::CorpusIndex::open) refuses unless
    /// [`IndexOptions::force`](crate::IndexOptions::force) says to write there
    /// deliberately.  Ownership is proved positively: the file must consist of
    /// sag2 tables and SQLite's own bookkeeping (`sqlite_*`, which `ANALYZE`
    /// writes), and prove sag2 origin — a `metadata.signature` of the
    /// signature's shape *on a file that still has the four core tables*, or
    /// this build's `rust_index_metadata.format_version` when one is missing.
    /// A lone `metadata` table holding an array of the right types is the
    /// accidental shape, not an index.  A file that proves origin but whose
    /// columns drifted is **not** this error — it is [`OpenError::SchemaDrift`]
    /// under `Strict`, and a rebuild otherwise.  A refused hot-journal file is
    /// verified on a private copy.  A file with no tables at all is an empty
    /// database and is accepted.  The file is left byte-identical.
    NotAnIndex {
        /// The tables that failed the check, in name order.
        tables: Vec<String>,
    },
    /// The file is this build's index, but its tables are not the schema this
    /// build reads (a renamed or dropped column, a missing core table).
    ///
    /// Not a foreign database: the provenance proves the file is an index, and
    /// a rebuild recreates every table this build reads.
    ///
    /// [`RebuildPolicy::Strict`](crate::RebuildPolicy::Strict) — the policy that
    /// never writes — and the read-only [`open`](crate::open) report this
    /// instead of rebuilding.  A builder with
    /// [`RebuildPolicy::OnCorpusChange`](crate::RebuildPolicy::OnCorpusChange)
    /// rebuilds instead and reports
    /// [`RebuildReason::SchemaDrift`](crate::RebuildReason::SchemaDrift) in
    /// [`OpenOutcome::rebuilt`](crate::OpenOutcome::rebuilt), but only when
    /// the decision table chose `Reuse` (the signature still matches); a
    /// signature mismatch is reported as
    /// [`RebuildReason::SignatureChanged`](crate::RebuildReason::SignatureChanged)
    /// and rebuilds anyway.
    /// [`RebuildPolicy::Always`](crate::RebuildPolicy::Always) rebuilds every
    /// file for its own policy reason
    /// ([`RebuildReason::CompiledIn`](crate::RebuildReason::CompiledIn)) and
    /// never reports `SchemaDrift`: the rebuild was not caused by the drift.
    SchemaDrift {
        /// The core tables that are missing and the other tables whose columns
        /// differ.
        tables: Vec<String>,
    },
    /// The file behind a live handle was rebuilt as another index.
    ///
    /// The reader pool noticed the database change and the persisted
    /// signature, provenance or statistics no longer match what the handle
    /// validated at open, so the rows and the cached statistics would describe
    /// different corpora.  Reopen the path.
    IndexReplaced {
        /// The persisted fact that changed, in the same vocabulary as
        /// [`QueryError::IndexReplaced`](crate::QueryError::IndexReplaced): a
        /// `metadata.signature` component (`fingerprint`, `chunk_chars`,
        /// `index_schema`, `source_dir`, `chunk_policy`,
        /// `plain_text_default`), `signature`, `rust_index_metadata` or
        /// `rust_index_metadata.<key>`, or `index_statistics`.
        field: String,
    },
    /// Building from the corpus failed.
    Build(BuildError),
    /// The analysis pipeline could not be resolved: a dictionary profile has no
    /// dictionary directory, this build has no `lindera` feature, or the
    /// dictionary is unreadable.
    Analysis(AnalysisError),
    /// `sag_register_rank` failed.
    RankExtension(i32),
    /// The cached statistics are unusable.
    Statistics(StatisticsError),
    /// SQLite itself failed.
    Sqlite(crate::SqliteError),
    /// The copy a hot-journal file is verified on could not be made or opened.
    ///
    /// The verdict on a hot journal is taken on a copy of the index and its
    /// journal in a sibling directory of the index.  Every failure of making
    /// or opening that copy is this error, naming the location that failed and
    /// the OS error (`No space left on device`, `Permission denied`, …).
    VerifyCopy {
        /// The copy location that failed: the sibling directory, the copied
        /// index, or its journal.
        path: PathBuf,
        /// What the failed step reported.
        source: std::io::Error,
    },
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::MissingDatabase(path) => {
                write!(formatter, "index not found: {}", path.display())
            }
            OpenError::Directory(_) => write!(formatter, "is a directory"),
            OpenError::NotARegularFile(path) => write!(
                formatter,
                "the index {} is not a regular file (a FIFO, socket or device); \
                 refusing to open it: opening it can block or is not a database",
                path.display()
            ),
            OpenError::MissingSignature => {
                write!(
                    formatter,
                    "database has no metadata row; refusing to guess its provenance"
                )
            }
            OpenError::SignatureMismatch { expected, found } => write!(
                formatter,
                "index signature mismatch: expected {expected}, found {found}"
            ),
            OpenError::IndexSignatureMismatch { field } => {
                write!(
                    formatter,
                    "index was built for a different corpus ({field})"
                )
            }
            OpenError::ForeignDatabase => write!(
                formatter,
                "database has chunks tables but no metadata row; refusing to drop its data"
            ),
            OpenError::UnsupportedIndexVersion { found, supported } => write!(
                formatter,
                "unsupported index format_version {found} (this build reads {supported})"
            ),
            OpenError::MissingVersionKey(key) => {
                write!(formatter, "rust_index_metadata is missing {key}")
            }
            OpenError::IncompatibleIndex {
                field,
                index,
                runtime,
            } => write!(
                formatter,
                "index {field} {index} is incompatible with runtime {runtime}"
            ),
            OpenError::AnalysisVersion { index, runtime } => match index {
                Some(found) => write!(
                    formatter,
                    "index analysis_version {found} is incompatible with runtime {runtime}"
                ),
                None => write!(
                    formatter,
                    "index has no analysis_version: a multilingual index built before \
                     the pipeline was versioned is stale by definition (this build \
                     writes {runtime}); rebuild it"
                ),
            },
            OpenError::AnalysisMismatch { index, expected } => match index {
                Some(found) if found == REMOVED_MULTILINGUAL_V1 => write!(
                    formatter,
                    "index analysis profile {found} is the removed language-less profile; \
                     rebuild the index with a language profile (for example {})",
                    Profile::Multilingual { language: Language::Ja }
                ),
                Some(found) => write!(
                    formatter,
                    "index analysis profile {found} cannot be read as {expected}"
                ),
                None => write!(
                    formatter,
                    "index predates analysis profiles (implicitly {}) and cannot be read as {expected}",
                    Profile::Sag2ZhV1
                ),
            },
            OpenError::SourceDirRequired => write!(
                formatter,
                "the index is a contentless `source_dir` build; pass the source tree it was \
                 built against (QueryOptions::source_dir / --source-dir). The reference cannot \
                 read it without one either (sag2.py:533-549)"
            ),
            OpenError::UnknownAnalysisProfile { value } => write!(
                formatter,
                "index analysis profile {value:?} is not one this build knows; \
                 rebuild the index with sag2-zh-v1 or multilingual-v1-<lang>"
            ),
            OpenError::HotJournal { journal } => write!(
                formatter,
                "the index has an interrupted transaction (hot journal {}); \
                 rebuild it",
                journal.display()
            ),
            OpenError::WalBeside { path, wal } => {
                write!(formatter, "{}", wal_beside_message(path, wal))
            }
            OpenError::WalMode { path } => {
                write!(formatter, "{}", wal_mode_message(path))
            }
            OpenError::NotAnIndex { tables } => write!(
                formatter,
                "the file is a SQLite database this build does not own \
                 (tables: {}); refusing to add sag2 tables, use a new path \
                 or --force to override",
                tables.join(", ")
            ),
            OpenError::SchemaDrift { tables } => write!(
                formatter,
                "the index is this build's, but its tables are not the schema \
                 this build reads (tables: {}); refusing to write under \
                 RebuildPolicy::Strict, rebuild it under OnCorpusChange or \
                 Always",
                tables.join(", ")
            ),
            OpenError::IndexReplaced { field } => write!(
                formatter,
                "the index was rebuilt while this handle was open: {field} \
                 no longer matches the state validated at open; reopen the path"
            ),
            OpenError::BuildUnavailable => write!(
                formatter,
                "index building needs a corpus; use CorpusIndex::open with the corpus rows"
            ),
            OpenError::Build(error) => write!(formatter, "cannot build the index: {error}"),
            OpenError::Analysis(error) => write!(formatter, "{error}"),
            OpenError::RankExtension(code) => {
                write!(
                    formatter,
                    "sag_register_rank failed with SQLite code {code}"
                )
            }
            OpenError::Statistics(error) => write!(formatter, "{error}"),
            OpenError::Sqlite(error) => write!(formatter, "{error}"),
            OpenError::VerifyCopy { path, source } => write!(
                formatter,
                "cannot verify the index: the copy {} could not be made or opened \
                 ({source}); the copy needs the index and journal bytes of free space \
                 and write permission on the index's directory",
                path.display()
            ),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            OpenError::VerifyCopy { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for OpenError {
    fn from(error: rusqlite::Error) -> Self {
        OpenError::Sqlite(error.into())
    }
}

impl From<StatisticsError> for OpenError {
    fn from(error: StatisticsError) -> Self {
        OpenError::Statistics(error)
    }
}

impl From<BuildError> for OpenError {
    fn from(error: BuildError) -> Self {
        OpenError::Build(error)
    }
}

impl From<AnalysisError> for OpenError {
    fn from(error: AnalysisError) -> Self {
        OpenError::Analysis(error)
    }
}
