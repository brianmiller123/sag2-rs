//! Index open: the `metadata.signature` check and the decision table
//! (`sag2.py:197-320`, design §3.4).
//!
//! The table separates two failure classes that must never be conflated:
//!
//! * **corpus signature changed** — this index was not built for this corpus,
//!   so rebuilding is allowed (and always reported through [`OpenOutcome`]);
//! * **provenance or version mismatch** — this index came from another
//!   implementation or format, so it is rejected and never rebuilt, because a
//!   rebuild would hide the inconsistency.
//!
//! The free [`open`] entry point has no corpus, so a decision that would build
//! returns [`OpenError::BuildUnavailable`]; [`CorpusIndex::open`] carries the
//! corpus and performs the build (§3.4).
//!
//! The analysis profile follows the same fail-closed rule: the profile a caller
//! reads with must match `rust_index_metadata.analysis`, because reading an
//! index with another tokenizer would mix two token streams.  A row without the
//! key predates profiles and is the reference pipeline.
//!
//! The dictionary a Japanese profile segments with is provenance too:
//! `rust_index_metadata.analysis_dict` records the fingerprint of the directory
//! the build loaded, and opening the index with another dictionary is an
//! [`OpenError::IncompatibleIndex`] whatever the rebuild policy says.
//! A dictionary-free build writes no such row (an absent row reads as
//! [`ANALYSIS_DICT_NONE`]), so a default index keeps exactly the ten design
//! §3.3 keys.  A profile that needs a dictionary and gets none is
//! [`OpenError::Analysis`] wrapping [`AnalysisError::DictionaryMissing`].
//!
//! The multilingual pipeline is versioned for the same reason.
//! `rust_index_metadata.analysis_version` records [`MULTILINGUAL_VERSION`] for
//! every non-default profile: the nine design version keys are identical across
//! multilingual pipeline revisions, so they cannot tell two token streams
//! apart.  An absent or different value is a stale index (one from before the
//! key existed is stale by definition); a rebuild policy replaces it, and a
//! read-only open reports [`OpenError::AnalysisVersion`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use sag2_core::{
    analysis::REMOVED_MULTILINGUAL_V1, AnalysisError, DictionaryAnalysis, Language, Profile,
    DEFAULT_CHUNK_CHARS,
};

use crate::build::{self, BuildError, Document};
use crate::pool::{QueryOptions, QueryPool};
use crate::signature::{changed_field, has_expected_format, resolve, signature, CHUNK_POLICY};
use crate::statistics::{self, Statistics, StatisticsError};
use crate::CorpusIndex;

/// `rust_index_metadata.format_version` this build reads and writes.
pub const FORMAT_VERSION: i64 = 1;

/// Distinguishes the verification directories of concurrent opens in this process.
static RECOVERY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// [`FORMAT_VERSION`] in the string form the provenance table stores.
pub const FORMAT_VERSION_STR: &str = "1";

/// The `rust_index_metadata` key that records the analysis profile.
pub const ANALYSIS_KEY: &str = "analysis";

/// The `rust_index_metadata` key that records the dictionary provenance.
pub const ANALYSIS_DICT_KEY: &str = "analysis_dict";

/// The `rust_index_metadata` key that records the multilingual pipeline
/// revision a non-default profile's tokens came from.
pub const ANALYSIS_VERSION_KEY: &str = "analysis_version";

/// The multilingual pipeline revision this build writes.
///
/// One constant for every `multilingual-v1-<lang>` profile: the value names the
/// pipeline (normaliser, word policy, language folds), not the language, so a
/// profile id keeps naming exactly one token stream.  Bump it whenever the
/// multilingual tokenizer or normaliser changes; an index recorded under another
/// value (or without the key, which every pre-batch index is) is stale by
/// definition and is rebuilt, never read with a tokenizer that did not produce
/// its tokens.  The reference profile records no such row.
pub const MULTILINGUAL_VERSION: &str = "ml-3";

/// The [`ANALYSIS_DICT_KEY`] value of a dictionary-free profile.
///
/// It is deliberately not a hash, so it can never collide with a
/// [`DictionaryAnalysis::fingerprint`] (64 lowercase hex digits).  No build
/// writes it - an absent row *is* this value, which keeps a default index at the
/// ten design §3.3 keys - but a hand-edited row equal to it still reads as a
/// dictionary-free provenance.
pub const ANALYSIS_DICT_NONE: &str = "none";

/// Design §3.3 example: every feature that changes the token stream is in the
/// version, `cjk` being the compatibility switch (design §2.4).
pub const TOKENIZER_VERSION: &str = "jieba-0.42.1/re_skip-1/nfkc-15.0.0/lower-15.0.0/cjk-on";

/// `data/dict.txt`, the certified jieba 0.42.1 dictionary
/// (`crates/sag2-core/data/PROVENANCE.md`).
pub const JIEBA_DICT_SHA256: &str =
    "7197c3211ddd98962b036cdf40324d1ea2bfaa12bd028e68faa70111a88e12a8";

/// DUCET 9.0.0 (`allkeys-9.0.0.txt` shipped with pyuca 1.2); P2 vendors the
/// same file for the collation.
pub const UCA_KEYS_SHA256: &str =
    "0633f4520c99f249b0c53aa1442cd2521702041fb00a32df944fec13c9da3ed5";

/// `crates/sag2-rank-sys/vendor/sag_rank.c` (design §9 R15).
pub const SAG_RANK_SHA256: &str =
    "a87ab48d4c6fecd57f9d9b4b86109a20917451766942a88d1a040f593025726b";

/// `unicodedata.unidata_version` of the reference interpreter.
pub const UNICODE_VERSION: &str = "15.0.0";

/// `pyuca.Collator.UCA_VERSION`.
pub const UCA_VERSION: &str = "9.0.0";

/// The SQLite version this build's amalgamation reports.
pub const SQLITE_VERSION: &str = "3.50.2";

/// The `rust_index_metadata` values the running build certifies (design §3.3).
#[derive(Debug, Clone, Copy)]
pub struct RuntimeVersions {
    /// Tokenizer identity.
    pub tokenizer_version: &'static str,
    /// Embedded jieba dictionary digest.
    pub jieba_dict_sha256: &'static str,
    /// `unicodedata.unidata_version` of the reference interpreter.
    pub unicode_version: &'static str,
    /// `pyuca` UCA version.
    pub uca_version: &'static str,
    /// Digest of the UCA key tables.
    pub uca_keys_sha256: &'static str,
    /// SQLite version this build links (the vendored amalgamation).
    pub sqlite_version: &'static str,
    /// Digest of the vendored `sag_rank.c`.
    pub sag_rank_sha256: &'static str,
    /// `sag2-index`'s own version, the troubleshooting anchor.
    pub sag2_rs_version: &'static str,
    /// `CHUNK_POLICY`.
    pub chunk_policy_version: &'static str,
}

/// The contract this build certifies (design §3.3).
pub const RUNTIME_VERSIONS: RuntimeVersions = RuntimeVersions {
    tokenizer_version: TOKENIZER_VERSION,
    jieba_dict_sha256: JIEBA_DICT_SHA256,
    unicode_version: UNICODE_VERSION,
    uca_version: UCA_VERSION,
    uca_keys_sha256: UCA_KEYS_SHA256,
    sqlite_version: SQLITE_VERSION,
    sag_rank_sha256: SAG_RANK_SHA256,
    sag2_rs_version: env!("CARGO_PKG_VERSION"),
    chunk_policy_version: CHUNK_POLICY,
};

/// How hard an open may try to make the index match the corpus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildPolicy {
    /// Never rebuild; a signature mismatch is an error (library default).
    Strict,
    /// Rebuild when the corpus signature changed (CLI/binding default, Python
    /// compatible).
    OnCorpusChange,
    /// Rebuild unless the index is unsupported or incompatible.
    Always,
}

/// The default [`IndexOptions::index_workers`]: the machine's available
/// parallelism, clamped to `1..=16`.
///
/// Chunking and tokenising in parallel changes no inserted row — the artifact
/// is byte-identical for every worker count (design §2.5) — so this is a
/// throughput knob, not a format one.  On the 8000-document corpus the measured
/// speedup is 1.00× / 1.84× / 3.15× / 4.55× at 1 / 2 / 4 / 8 workers.  Above
/// eight, 12 and 16 workers build in 2,649 ms and 2,373 ms against 2,791 ms at
/// eight (median of two measured samples, 16 CPUs), and 24 / 32 workers regress
/// to 2,444 ms / 2,453 ms as the oversubscribed threads contend.  The serial
/// insert, `CREATE INDEX`, `optimize` and statistics phases bound what the
/// preparation threads can recover, and every extra worker costs peak RSS —
/// about 1.0 MiB per worker over the 1→8 range, and 0.83 MiB per worker over
/// 8→32 — so the clamp
/// stops at the measured knee — 16 is the logical CPU count that knee sits on —
/// instead of with the parallelism the machine reports.  An explicit count
/// still overrides.
pub fn default_index_workers() -> usize {
    std::thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(1)
        .clamp(1, 16)
}

/// Options for [`open`].
#[derive(Debug, Clone)]
pub struct IndexOptions {
    /// Chunk target in characters ([`sag2_core::DEFAULT_CHUNK_CHARS`]).
    pub chunk_chars: usize,
    /// `index_workers` (`sag2.py:196`): documents are chunked and tokenised in
    /// this many threads.  Defaults to [`default_index_workers`] (available
    /// parallelism clamped to `1..=16`).  The inserted rows are byte-identical
    /// for every value (design §2.5), so this is a throughput knob, not a
    /// format one.
    pub index_workers: usize,
    /// Build the contentless `source_dir` layout against this directory, and
    /// read the resulting index's chunk text back from it.
    ///
    /// The value is part of `metadata.signature`, so a build against another
    /// tree is a different index.  A materialised index (this is `None`)
    /// ignores a source tree supplied at read time.
    pub source_dir: Option<PathBuf>,
    /// The analysis profile the index is built and read with.
    ///
    /// Persisted as `rust_index_metadata.analysis`; opening an index under a
    /// different profile is refused rather than silently re-tokenised.
    pub profile: Profile,
    /// The lindera dictionary directory a Japanese `profile` needs.
    ///
    /// The directory holds a compiled ipadic (`metadata.json`, `char_def.bin`,
    /// `unk.bin`, `matrix.mtx`, `dict.trie`, `dict.valsidx`, `dict.vals`,
    /// `dict.wordsidx`, `dict.words`).  It is loaded once per open and its
    /// fingerprint is recorded as `rust_index_metadata.analysis_dict`.  A
    /// Japanese profile without it fails closed
    /// ([`AnalysisError::DictionaryMissing`]); every other profile has no
    /// dictionary to read and refuses one
    /// ([`AnalysisError::DictionaryUnused`]).
    ///
    /// Requires the `lindera` feature; without it such a profile is
    /// [`AnalysisError::DictionaryUnsupported`].
    pub dictionary_dir: Option<PathBuf>,
    /// How hard the open may try to make the index match the corpus.
    pub rebuild: RebuildPolicy,
    /// Build inside a database this build does not own (`--force`).
    ///
    /// [`CorpusIndex::open`] refuses to create the sag2 tables in an existing
    /// SQLite file whose tables are not part of the sag2 schema: a mistyped
    /// `--output` would otherwise add a whole index inside the user's database
    /// and replace a same-shaped `metadata` row.  Set this to accept that
    /// deliberately.
    ///
    /// This is not the switch for a drifted index: a file that proves it is
    /// this build's but whose tables changed is rebuilt under a rebuild policy,
    /// and only [`RebuildPolicy::Strict`] reports [`OpenError::SchemaDrift`].
    /// `force` means "someone else's file", drift means "our file, wrong
    /// schema"; it overrides only the refusal of a foreign file and never
    /// suppresses the drift verdict.
    pub force: bool,
}

impl IndexOptions {
    /// Reject options no build can honour, before any file or dictionary is
    /// touched.
    ///
    /// A target below [`sag2_core::MIN_CHUNK_CHARS`] is the reference
    /// `ValueError` (`chunking.py:66`); reporting it here keeps a rejected
    /// invocation from creating or truncating the output file.
    fn validate(&self) -> Result<(), OpenError> {
        if self.chunk_chars < sag2_core::MIN_CHUNK_CHARS {
            return Err(OpenError::Build(BuildError::Chunk(
                sag2_core::ChunkError::TargetTooSmall {
                    target: self.chunk_chars,
                },
            )));
        }
        Ok(())
    }
}

impl Default for IndexOptions {
    fn default() -> Self {
        IndexOptions {
            chunk_chars: DEFAULT_CHUNK_CHARS,
            index_workers: default_index_workers(),
            source_dir: None,
            profile: Profile::Sag2ZhV1,
            dictionary_dir: None,
            rebuild: RebuildPolicy::Strict,
            force: false,
        }
    }
}

/// What the open did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAction {
    /// The existing index was used as-is.
    Reused,
    /// No index was present and the corpus was built.
    Built,
    /// The index was rebuilt from the corpus.
    Rebuilt,
}

/// Why a rebuild happened; always surfaced, never silent.
///
/// This enum is `#[non_exhaustive]`: a new variant is not a breaking change, so
/// downstream matches must carry a wildcard arm (`other => …`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RebuildReason {
    /// No index file was present.
    MissingIndex,
    /// The corpus signature changed.
    SignatureChanged {
        /// The signature component that differs (`changed_field`'s name).
        field: &'static str,
    },
    /// The file has index tables but no usable provenance row.
    CompiledIn,
    /// The index records another multilingual pipeline revision, or none: its
    /// tokens came from a tokenizer this build no longer has.
    AnalysisVersionChanged,
    /// A sibling rollback journal is hot: an interrupted transaction left the
    /// file mid-write, and only a write-capable open can roll it back.
    HotJournal,
    /// The file is this build's index, but its tables are not the schema this
    /// build reads (a column was renamed or dropped, or a core table is
    /// missing).  A rebuild recreates the tables this build reads, so the drift
    /// is repaired instead of demanding `IndexOptions::force` — which is for
    /// databases this build does not own.  Reported when the decision table
    /// chose `Reuse`; `Always` reports `CompiledIn` because it rebuilds every
    /// file regardless of its schema.
    SchemaDrift,
}

/// The observable outcome of [`open`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOutcome {
    /// What happened to the file.
    pub action: OpenAction,
    /// Why it was rebuilt, when it was.
    pub rebuilt: Option<RebuildReason>,
}

impl OpenOutcome {
    fn reused() -> Self {
        OpenOutcome {
            action: OpenAction::Reused,
            rebuilt: None,
        }
    }
}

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
    /// `format_version` is not [`FORMAT_VERSION`]; never rebuilt.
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
    /// policy replaces the artifact, and [`RebuildPolicy::Strict`] never
    /// writes.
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
    /// `wal` names the file to delete.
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
    /// [`CorpusIndex::open`] refuses unless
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
    /// [`RebuildPolicy::Strict`] — the policy that never writes — and the
    /// read-only [`open`] report this instead of rebuilding.  A builder with
    /// [`RebuildPolicy::OnCorpusChange`] rebuilds instead and reports
    /// [`RebuildReason::SchemaDrift`] in [`OpenOutcome::rebuilt`], but only when
    /// the decision table chose `Reuse` (the signature still matches); a
    /// signature mismatch is reported as
    /// [`RebuildReason::SignatureChanged`](crate::RebuildReason::SignatureChanged)
    /// and rebuilds anyway.  [`RebuildPolicy::Always`] rebuilds every file for
    /// its own policy reason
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
    /// Every `sqlite_master` table.
    ///
    /// This is the evidence the build's ownership check reads: a file is a
    /// sag2 index only if every table is a sag2 table or SQLite's own
    /// bookkeeping (`sqlite_*`, which `ANALYZE` writes), its provenance proves
    /// sag2 origin, and the core tables have the columns this build reads (see
    /// [`CorpusIndex::open`]).  Empty for a missing file and when a hot journal
    /// short-circuits [`inspect`]: the file is mid-write and cannot be read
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
enum Ownership {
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
fn ownership(path: &Path, existing: &ExistingIndex) -> Result<Ownership, OpenError> {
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

/// Everything a live handle validated about the file at open, re-checked when
/// the file changes underneath it.
///
/// A reader notices commits through `(data_version, total_changes)`, and a
/// commit may be another corpus rebuilt in place.  The rows a query reads and
/// the statistics this index cached must describe the same corpus, so the pool
/// compares this identity with the file inside the query's own read snapshot
/// and fails the query when any part of it moved.  The statistics are shared
/// with [`CorpusIndex`] through an `Arc` rather than copied, so the identity
/// costs one reference count, not a second frequency map.
#[derive(Debug, Clone)]
pub(crate) struct IndexIdentity {
    /// `metadata.signature`: the corpus the rows were built from.
    signature: String,
    /// `rust_index_metadata`: the token stream the rows were built with.
    provenance: Option<BTreeMap<String, String>>,
    /// `index_statistics.data`: the corpus statistics this handle caches.
    statistics: Arc<Statistics>,
}

impl IndexIdentity {
    pub(crate) fn new(
        signature: String,
        provenance: Option<BTreeMap<String, String>>,
        statistics: Arc<Statistics>,
    ) -> Self {
        IndexIdentity {
            signature,
            provenance,
            statistics,
        }
    }

    /// The identity of the file at `path` (`#[cfg(test)]`).
    ///
    /// The pool unit tests build their pools directly instead of through
    /// [`open_readonly_with`], so they need the identity that entry point would
    /// have built.
    #[cfg(test)]
    pub(crate) fn read(path: &Path) -> Result<Self, OpenError> {
        let existing = inspect(path)?;
        let signature = existing.signature.ok_or(OpenError::MissingSignature)?;
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let statistics = Arc::new(statistics::load(&db, &signature)?);
        Ok(IndexIdentity::new(
            signature,
            existing.rust_metadata,
            statistics,
        ))
    }

    /// The first part of this identity that the file behind `db` no longer
    /// matches, if any.
    ///
    /// This runs only when a reader has already observed a commit, so the
    /// unchanged path costs exactly the `(data_version, total_changes)` sample
    /// the pool took before and no SQL.  The signature is reported first
    /// because it is the fact a rebuild changes, then provenance, then the
    /// cached statistics.
    pub(crate) fn changed_field(&self, db: &Connection) -> Result<Option<String>, rusqlite::Error> {
        let signature: Option<String> = db
            .query_row("SELECT signature FROM metadata LIMIT 1", [], |row| {
                row.get(0)
            })
            .optional()?;
        if signature.as_deref() != Some(self.signature.as_str()) {
            return Ok(Some(match &signature {
                Some(found) => changed_field(&self.signature, found).to_owned(),
                None => "signature".to_owned(),
            }));
        }
        let has_provenance: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' \
             AND name='rust_index_metadata')",
            [],
            |row| row.get(0),
        )?;
        let provenance = if has_provenance {
            Some(rust_metadata_rows(db)?)
        } else {
            None
        };
        if provenance != self.provenance {
            let empty = BTreeMap::new();
            let own = self.provenance.as_ref().unwrap_or(&empty);
            let observed = provenance.as_ref().unwrap_or(&empty);
            let field = own
                .keys()
                .chain(observed.keys())
                .find(|key| own.get(*key) != observed.get(*key))
                .map_or_else(
                    || "rust_index_metadata".to_owned(),
                    |key| format!("rust_index_metadata.{key}"),
                );
            return Ok(Some(field));
        }
        match statistics::load(db, &self.signature) {
            Ok(statistics) if statistics == *self.statistics => Ok(None),
            _ => Ok(Some("index_statistics".to_owned())),
        }
    }
}

/// The outcome of the decision table (design §3.4).
#[derive(Debug)]
pub enum Decision {
    /// No usable index: build one.
    Build,
    /// Reuse the existing index.
    Reuse,
    /// Rebuild the existing index for the given reason.
    Rebuild(RebuildReason),
    /// Refuse to touch the index.
    Reject(OpenError),
}

/// Apply the §3.4 decision table.
///
/// `profile` is the analysis profile the caller reads with.  An index built
/// under another profile is rejected under every [`RebuildPolicy`] - before the
/// signature is even considered - because a rebuild would silently replace the
/// token stream the file was built for.  A hot journal
/// ([`ExistingIndex::hot_journal`]) is decided before anything else: the file is
/// mid-write, so no table or signature in it is trustworthy; a rebuild policy
/// rebuilds it ([`RebuildReason::HotJournal`]) and `Strict` refuses with
/// [`OpenError::HotJournal`].  A multilingual profile additionally
/// requires the recorded [`ANALYSIS_VERSION_KEY`] to name this build's
/// [`MULTILINGUAL_VERSION`]; a stale or unrecorded pipeline revision is a
/// rebuild under [`RebuildPolicy::OnCorpusChange`] and
/// [`RebuildPolicy::Always`], and a rejection under [`RebuildPolicy::Strict`].
///
/// This is the dictionary-free form: a profile that does not segment with a
/// dictionary has no fingerprint, so [`decide_with_dictionary`] is the entry
/// point that also compares `rust_index_metadata.analysis_dict`.
pub fn decide(
    policy: RebuildPolicy,
    existing: &ExistingIndex,
    expected_signature: &str,
    runtime: &RuntimeVersions,
    profile: Profile,
) -> Decision {
    decide_with_dictionary(policy, existing, expected_signature, runtime, profile, None)
}

/// [`decide`] with the dictionary fingerprint the caller resolved.
///
/// `dictionary` is the [`DictionaryAnalysis::fingerprint`] of the directory the
/// profile was resolved with, or `None` for a dictionary-free profile.  An index
/// recorded with another dictionary is refused under every [`RebuildPolicy`],
/// exactly like a profile mismatch: rebuilding would replace the token stream
/// the index was built for.
pub fn decide_with_dictionary(
    policy: RebuildPolicy,
    existing: &ExistingIndex,
    expected_signature: &str,
    runtime: &RuntimeVersions,
    profile: Profile,
    dictionary: Option<&str>,
) -> Decision {
    if !existing.file_exists {
        return Decision::Build;
    }
    // A hot journal is a half-applied write: no table or signature in the file
    // can be trusted until a write-capable open rolls it back.  Decide before
    // reading anything else, so the reason names the journal instead of a
    // signature that is merely a consequence of it.  `Strict` never writes, so
    // it reports the condition instead of rebuilding.
    if let Some(journal) = &existing.hot_journal {
        return match policy {
            RebuildPolicy::Strict => Decision::Reject(OpenError::HotJournal {
                journal: journal.clone(),
            }),
            RebuildPolicy::OnCorpusChange | RebuildPolicy::Always => {
                Decision::Rebuild(RebuildReason::HotJournal)
            }
        };
    }
    if !existing.has_metadata_row {
        return if existing.has_index_tables {
            match policy {
                RebuildPolicy::Always => Decision::Rebuild(RebuildReason::CompiledIn),
                RebuildPolicy::Strict | RebuildPolicy::OnCorpusChange => {
                    Decision::Reject(OpenError::ForeignDatabase)
                }
            }
        } else {
            Decision::Build
        };
    }

    // The analysis profile and its dictionary are checked before the corpus
    // signature: an index built by another pipeline is refused whatever the
    // signature says, because a rebuild would replace the token stream it was
    // built for.
    let analysis = existing
        .rust_metadata
        .as_ref()
        .and_then(|metadata| metadata.get("analysis").map(String::as_str));
    if let Err(error) = check_analysis(analysis, profile) {
        return Decision::Reject(error);
    }
    // A multilingual index must record the pipeline that produced its tokens.
    // An index from before the key existed, or under another revision, is stale
    // by definition: a rebuild policy replaces it, `Strict` reports why.
    if let Err(error) = check_analysis_version(existing.rust_metadata.as_ref(), profile) {
        return match policy {
            RebuildPolicy::Strict => Decision::Reject(error),
            RebuildPolicy::OnCorpusChange | RebuildPolicy::Always => {
                Decision::Rebuild(RebuildReason::AnalysisVersionChanged)
            }
        };
    }
    if let Err(error) = check_dictionary(existing.rust_metadata.as_ref(), dictionary) {
        return Decision::Reject(error);
    }

    let stored = existing.signature.as_deref().unwrap_or_default();
    if stored != expected_signature {
        let field = changed_field(expected_signature, stored);
        return match policy {
            RebuildPolicy::Strict => Decision::Reject(OpenError::IndexSignatureMismatch { field }),
            RebuildPolicy::OnCorpusChange | RebuildPolicy::Always => {
                Decision::Rebuild(RebuildReason::SignatureChanged { field })
            }
        };
    }

    match &existing.rust_metadata {
        None => match policy {
            // Python-built index: readable, provenance is `Python`.
            RebuildPolicy::Always => Decision::Rebuild(RebuildReason::CompiledIn),
            RebuildPolicy::Strict | RebuildPolicy::OnCorpusChange => Decision::Reuse,
        },
        Some(metadata) => match check_versions(metadata, runtime, profile, dictionary) {
            Err(error) => Decision::Reject(error),
            Ok(()) => match policy {
                RebuildPolicy::Always => Decision::Rebuild(RebuildReason::CompiledIn),
                RebuildPolicy::Strict | RebuildPolicy::OnCorpusChange => Decision::Reuse,
            },
        },
    }
}

/// Compare the recorded `analysis` value with the requested profile.
///
/// A row without the key predates profiles; it was tokenised by the reference
/// pipeline, so it reads as [`Profile::Sag2ZhV1`] and nothing else.
fn check_analysis(stored: Option<&str>, profile: Profile) -> Result<(), OpenError> {
    match stored {
        Some(value) if value == profile.as_str() => Ok(()),
        Some(value) => Err(OpenError::AnalysisMismatch {
            index: Some(value.to_owned()),
            expected: profile,
        }),
        None if profile == Profile::Sag2ZhV1 => Ok(()),
        None => Err(OpenError::AnalysisMismatch {
            index: None,
            expected: profile,
        }),
    }
}

/// Require the recorded multilingual pipeline revision.
///
/// The reference profile records no `analysis_version` row and is unaffected:
/// its token stream is the one the nine design version keys already certify.
/// A multilingual profile must record the revision that produced its tokens,
/// because those same nine keys are identical across pipeline revisions and
/// cannot tell one stream from another.  An absent row belongs to an index from
/// before the pipeline was versioned, which is stale by definition.
fn check_analysis_version(
    metadata: Option<&BTreeMap<String, String>>,
    profile: Profile,
) -> Result<(), OpenError> {
    if profile == Profile::Sag2ZhV1 {
        return Ok(());
    }
    let stored =
        metadata.and_then(|metadata| metadata.get(ANALYSIS_VERSION_KEY).map(String::as_str));
    match stored {
        Some(value) if value == MULTILINGUAL_VERSION => Ok(()),
        Some(value) => Err(OpenError::AnalysisVersion {
            index: Some(value.to_owned()),
            runtime: MULTILINGUAL_VERSION,
        }),
        None => Err(OpenError::AnalysisVersion {
            index: None,
            runtime: MULTILINGUAL_VERSION,
        }),
    }
}

/// Compare the recorded dictionary fingerprint with the resolved one.
///
/// `dictionary` is the fingerprint of the directory the profile was resolved
/// with, or `None` for a dictionary-free profile; the recorded value is
/// [`ANALYSIS_DICT_NONE`] for the same case.  A row without the key predates
/// this provenance and is `"none"`, so every index built before the dictionary
/// profiles still opens.  Any other difference is
/// [`OpenError::IncompatibleIndex`] - a provenance mismatch, never a rebuild.
fn check_dictionary(
    metadata: Option<&BTreeMap<String, String>>,
    dictionary: Option<&str>,
) -> Result<(), OpenError> {
    let expected = dictionary.unwrap_or(ANALYSIS_DICT_NONE);
    let stored = metadata.and_then(|metadata| metadata.get(ANALYSIS_DICT_KEY).map(String::as_str));
    match stored {
        Some(value) if value == expected => Ok(()),
        None if expected == ANALYSIS_DICT_NONE => Ok(()),
        Some(value) => Err(OpenError::IncompatibleIndex {
            field: ANALYSIS_DICT_KEY,
            index: value.to_owned(),
            runtime: expected.to_owned(),
        }),
        None => Err(OpenError::IncompatibleIndex {
            field: ANALYSIS_DICT_KEY,
            index: ANALYSIS_DICT_NONE.to_owned(),
            runtime: expected.to_owned(),
        }),
    }
}

fn check_versions(
    metadata: &BTreeMap<String, String>,
    runtime: &RuntimeVersions,
    profile: Profile,
    dictionary: Option<&str>,
) -> Result<(), OpenError> {
    let format = metadata
        .get("format_version")
        .ok_or(OpenError::MissingVersionKey("format_version"))?;
    let found = format
        .parse::<i64>()
        .map_err(|_| OpenError::UnsupportedIndexVersion {
            found: -1,
            supported: FORMAT_VERSION,
        })?;
    if found != FORMAT_VERSION {
        return Err(OpenError::UnsupportedIndexVersion {
            found,
            supported: FORMAT_VERSION,
        });
    }
    // Design §3.3: the v1 key set is fixed.  Design §3.2 rule 4 only makes
    // *unknown* keys ignorable; a required key that is absent is a rejection.
    let checks: [(&'static str, &'static str); 9] = [
        ("tokenizer_version", runtime.tokenizer_version),
        ("chunk_policy_version", runtime.chunk_policy_version),
        ("jieba_dict_sha256", runtime.jieba_dict_sha256),
        ("unicode_version", runtime.unicode_version),
        ("uca_version", runtime.uca_version),
        ("uca_keys_sha256", runtime.uca_keys_sha256),
        ("sqlite_version", runtime.sqlite_version),
        ("sag_rank_sha256", runtime.sag_rank_sha256),
        ("sag2_rs_version", runtime.sag2_rs_version),
    ];
    for (field, expected) in checks {
        let stored = metadata
            .get(field)
            .ok_or(OpenError::MissingVersionKey(field))?;
        if stored == expected {
            continue;
        }
        return Err(OpenError::IncompatibleIndex {
            field,
            index: stored.clone(),
            runtime: expected.to_owned(),
        });
    }
    check_analysis(metadata.get("analysis").map(String::as_str), profile)?;
    check_analysis_version(Some(metadata), profile)?;
    check_dictionary(Some(metadata), dictionary)
}

/// `<path><suffix>`: a file SQLite derives from the database filename, in the
/// same directory — the rollback journal (`-journal`) and the write-ahead
/// log (`-wal`).
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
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
/// file (left to the existing error path, and never opened — a FIFO would
/// block), a file shorter than the 100-byte header or without the SQLite
/// magic (SQLite reports both as it always did), and a header the call could
/// not read (SQLite cannot open the file either).  At most 100 bytes are read
/// and the sibling is looked up with one [`symlink_metadata`](std::fs::symlink_metadata)
/// call; nothing is written.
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

/// Read the open-relevant facts about `path` without writing anything.
///
/// This is the choke point every open of an index goes through first —
/// [`open`], [`CorpusIndex::open`], [`open_readonly`], [`open_recorded`], the
/// ownership check, and the gate tool's own read-only connection — so it is
/// where [`refuse_wal`] runs: a write-ahead-log file is refused here, before
/// SQLite opens it and before a hot-journal verdict copies anything.
pub fn inspect(path: &Path) -> Result<ExistingIndex, OpenError> {
    if path.is_dir() {
        return Err(OpenError::Directory(path.to_owned()));
    }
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
    let journal = sibling(path, "-journal");
    if is_hot_journal(&journal) {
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
    Ok(ExistingIndex {
        file_exists: true,
        hot_journal: None,
        has_index_tables,
        has_metadata_row,
        signature,
        rust_metadata,
        tables,
    })
}

/// Every `rust_index_metadata` key/value row.
fn rust_metadata_rows(db: &Connection) -> Result<BTreeMap<String, String>, rusqlite::Error> {
    let mut entries = BTreeMap::new();
    let mut statement = db.prepare("SELECT key, value FROM rust_index_metadata")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        entries.insert(row.get::<_, String>(0)?, row.get::<_, String>(1)?);
    }
    Ok(entries)
}

/// Open an existing index, applying the §3.4 decision table.
///
/// A decision to build is reported as [`OpenError::BuildUnavailable`]: this
/// entry point has no corpus, and half-building an index is worse than saying
/// so.  [`CorpusIndex::open`] is the builder.  A `Reuse` decision on a file
/// whose tables drifted from this build's schema is reported as
/// [`OpenError::SchemaDrift`] for the same reason: reusing it cannot work — the
/// reader would fail on the first missing column — and this entry point has
/// nothing to rebuild it from.
pub fn open(
    path: &Path,
    options: &IndexOptions,
    fingerprint: &str,
) -> Result<(CorpusIndex, OpenOutcome), OpenError> {
    options.validate()?;
    let dictionary =
        DictionaryAnalysis::resolve(options.profile, options.dictionary_dir.as_deref())?
            .map(Arc::new);
    let expected = signature(
        fingerprint,
        options.chunk_chars,
        options.source_dir.as_deref(),
    );
    let existing = inspect(path)?;
    let decision = decide_with_dictionary(
        options.rebuild,
        &existing,
        &expected,
        &RUNTIME_VERSIONS,
        options.profile,
        dictionary.as_deref().map(DictionaryAnalysis::fingerprint),
    );
    if matches!(decision, Decision::Reuse) {
        if let Ownership::Drift(tables) = ownership(path, &existing)? {
            return Err(OpenError::SchemaDrift { tables });
        }
    }
    match decision {
        Decision::Reject(error) => Err(error),
        Decision::Build | Decision::Rebuild(_) => Err(OpenError::BuildUnavailable),
        Decision::Reuse => Ok((
            open_readonly_with(
                path,
                &expected,
                options.profile,
                dictionary,
                QueryOptions {
                    source_dir: options.source_dir.clone(),
                    ..QueryOptions::default()
                },
                &RUNTIME_VERSIONS,
                None,
            )?,
            OpenOutcome::reused(),
        )),
    }
}

impl CorpusIndex {
    /// Build or reuse the index for `corpus` (`sag2.py:197-311`, design §2.5).
    ///
    /// With `options.source_dir` the index is written (contentless FTS plus
    /// `source_files`), and the returned handle reads its chunk text back from
    /// the same tree (`sag2.py:533-558`). A materialised index clears the
    /// option at open, so passing a source tree cannot change its results.
    ///
    /// Two conditions on an existing file are kept apart.  A database this
    /// build does not own — a table that is neither sag2's nor SQLite's, or
    /// sag2 names without proven provenance — is refused with
    /// [`OpenError::NotAnIndex`] unless [`IndexOptions::force`] accepts the
    /// write.  A file that *is* this build's index but whose tables drifted
    /// from the schema this build reads (a renamed or dropped column, a missing
    /// core table) is rebuilt under a rebuild policy and reported as
    /// [`RebuildReason::SchemaDrift`] when the policy chose `Reuse`;
    /// [`RebuildPolicy::Strict`], which never writes, reports
    /// [`OpenError::SchemaDrift`] instead, and [`RebuildPolicy::Always`]
    /// rebuilds every file for its own policy reason (`CompiledIn`).
    pub fn open(
        path: &Path,
        corpus: &[Document<'_>],
        fingerprint: &str,
        options: IndexOptions,
    ) -> Result<(Self, OpenOutcome), OpenError> {
        options.validate()?;
        let dictionary =
            DictionaryAnalysis::resolve(options.profile, options.dictionary_dir.as_deref())?
                .map(Arc::new);
        let expected = signature(
            fingerprint,
            options.chunk_chars,
            options.source_dir.as_deref(),
        );
        let existing = inspect(path)?;
        let mut decision = decide_with_dictionary(
            options.rebuild,
            &existing,
            &expected,
            &RUNTIME_VERSIONS,
            options.profile,
            dictionary.as_deref().map(DictionaryAnalysis::fingerprint),
        );
        // An unrelated SQLite file is not an index output: writing there adds
        // the sag2 tables inside the user's database and replaces a same-shaped
        // `metadata` row.  Only the writing decisions refuse it (reusing an
        // index only reads its own tables), and `--force` accepts the write.
        // Ownership is proved positively — sag2 tables and SQLite's own
        // bookkeeping only, provenance the signature shape can vouch for only
        // on a file that still has the core tables (or this build's
        // `format_version`), and the columns this build reads — so a user file
        // whose only table is called `metadata` is refused; a hot journal is
        // decided on a recovered copy, because the table list cannot be read
        // from the mid-write file itself and the original must stay
        // byte-identical either way.
        //
        // A proven index whose schema drifted is not foreign.  The decision
        // table saw only the signature, so it may have chosen `Reuse`, which
        // cannot work: the reader would fail on the first missing column.  A
        // rebuild recreates every table this build reads, so that is what a
        // rebuild policy does; `Strict` never writes and reports the drift.
        // `force` is checked inside the `Foreign` arm on purpose: it accepts
        // someone else's file, but it does not switch off the drift verdict.
        //
        // A rejected decision returns its own error below whatever the verdict
        // would be, so the verdict is not taken: it would copy a hot-journal
        // index beside itself, which `RebuildPolicy::Strict` — the policy that
        // never writes — must neither do nor fail for.
        if !matches!(decision, Decision::Reject(_)) {
            match ownership(path, &existing)? {
                Ownership::Foreign(tables)
                    if !options.force
                        && matches!(decision, Decision::Build | Decision::Rebuild(_)) =>
                {
                    return Err(OpenError::NotAnIndex { tables });
                }
                Ownership::Drift(tables) if matches!(decision, Decision::Reuse) => {
                    decision = match options.rebuild {
                        RebuildPolicy::Strict => return Err(OpenError::SchemaDrift { tables }),
                        RebuildPolicy::OnCorpusChange | RebuildPolicy::Always => {
                            Decision::Rebuild(RebuildReason::SchemaDrift)
                        }
                    };
                }
                Ownership::Owned | Ownership::Foreign(_) | Ownership::Drift(_) => {}
            }
        }
        // P-8: a build returns the statistics it just wrote, so the read-only
        // open below does not re-parse the `index_statistics` JSON row.
        let (outcome, built_statistics) = match decision {
            Decision::Reject(error) => return Err(error),
            Decision::Reuse => (OpenOutcome::reused(), None),
            Decision::Build => (
                OpenOutcome {
                    action: OpenAction::Built,
                    rebuilt: None,
                },
                Some(build::build(
                    path,
                    corpus,
                    fingerprint,
                    &options,
                    &RUNTIME_VERSIONS,
                    dictionary.as_deref(),
                )?),
            ),
            Decision::Rebuild(reason) => (
                OpenOutcome {
                    action: OpenAction::Rebuilt,
                    rebuilt: Some(reason),
                },
                Some(build::build(
                    path,
                    corpus,
                    fingerprint,
                    &options,
                    &RUNTIME_VERSIONS,
                    dictionary.as_deref(),
                )?),
            ),
        };
        Ok((
            open_readonly_with(
                path,
                &expected,
                options.profile,
                dictionary,
                QueryOptions {
                    source_dir: options.source_dir.clone(),
                    ..QueryOptions::default()
                },
                &RUNTIME_VERSIONS,
                built_statistics,
            )?,
            outcome,
        ))
    }
}

/// Open `path` read-only, verifying that it was built for `expected_signature`
/// and `profile`.
///
/// This entry point resolves no dictionary, so a Japanese `profile` fails with
/// [`OpenError::Analysis`] wrapping [`AnalysisError::DictionaryMissing`].  Use
/// [`open`] with `IndexOptions::dictionary_dir` when the index needs a
/// dictionary.
pub fn open_readonly(
    path: &Path,
    expected_signature: &str,
    profile: Profile,
    options: QueryOptions,
) -> Result<CorpusIndex, OpenError> {
    let dictionary = DictionaryAnalysis::resolve(profile, None)?.map(Arc::new);
    let index = open_readonly_with(
        path,
        expected_signature,
        profile,
        dictionary,
        options,
        &RUNTIME_VERSIONS,
        None,
    )?;
    // "Open for reading proves openable": the reader connections are the only
    // part a builder-returned index would otherwise open lazily, so a read-only
    // open reports `RankExtension` here, before any caller sees the index.
    index.warm()?;
    Ok(index)
}

/// Open an existing index as the profile and dictionary it records.
///
/// This is the entry point for a caller that does not know how the file was
/// built: the profile comes from `rust_index_metadata.analysis` (a row without
/// the key is [`Profile::Sag2ZhV1`], and an unparseable one is
/// [`OpenError::UnknownAnalysisProfile`]), and `dictionary_dir` resolves the
/// runtime dictionary a Japanese index records.  The recorded
/// provenance is still validated: the signature, the version keys, the profile
/// and the dictionary fingerprint all have to agree.
pub fn open_recorded(
    path: &Path,
    dictionary_dir: Option<&Path>,
    options: QueryOptions,
) -> Result<CorpusIndex, OpenError> {
    let existing = inspect(path)?;
    if !existing.file_exists {
        return Err(OpenError::MissingDatabase(path.to_owned()));
    }
    if let Some(journal) = &existing.hot_journal {
        return Err(OpenError::HotJournal {
            journal: journal.clone(),
        });
    }
    let signature = existing
        .signature
        .clone()
        .ok_or(OpenError::MissingSignature)?;
    let profile = recorded_profile(&existing)?;
    let dictionary = DictionaryAnalysis::resolve(profile, dictionary_dir)?.map(Arc::new);
    let index = open_readonly_with(
        path,
        &signature,
        profile,
        dictionary,
        options,
        &RUNTIME_VERSIONS,
        None,
    )?;
    index.warm()?;
    Ok(index)
}

/// The profile [`ExistingIndex`] records, without opening the file.
///
/// A file with no `analysis` row was built by the reference pipeline (or by
/// this port before profiles existed), so it reads as [`Profile::Sag2ZhV1`].
pub fn recorded_profile(existing: &ExistingIndex) -> Result<Profile, OpenError> {
    let stored = existing
        .rust_metadata
        .as_ref()
        .and_then(|metadata| metadata.get(ANALYSIS_KEY));
    match stored {
        None => Ok(Profile::Sag2ZhV1),
        Some(value) => value
            .parse::<Profile>()
            .map_err(|_| OpenError::UnknownAnalysisProfile {
                value: value.clone(),
            }),
    }
}

fn open_readonly_with(
    path: &Path,
    expected_signature: &str,
    profile: Profile,
    dictionary: Option<Arc<DictionaryAnalysis>>,
    options: QueryOptions,
    runtime: &RuntimeVersions,
    built_statistics: Option<Statistics>,
) -> Result<CorpusIndex, OpenError> {
    let existing = inspect(path)?;
    if !existing.file_exists {
        return Err(OpenError::MissingDatabase(path.to_owned()));
    }
    // A read-only open cannot roll the journal back; report the condition with
    // the same dedicated error the decision table uses for `Strict`.
    if let Some(journal) = &existing.hot_journal {
        return Err(OpenError::HotJournal {
            journal: journal.clone(),
        });
    }
    let stored = existing.signature.ok_or(OpenError::MissingSignature)?;
    if stored != expected_signature {
        return Err(OpenError::SignatureMismatch {
            expected: expected_signature.to_owned(),
            found: stored,
        });
    }
    let dictionary_fingerprint = dictionary.as_deref().map(DictionaryAnalysis::fingerprint);
    match &existing.rust_metadata {
        Some(metadata) => check_versions(metadata, runtime, profile, dictionary_fingerprint)?,
        None => {
            check_analysis(None, profile)?;
            check_dictionary(None, dictionary_fingerprint)?;
        }
    }

    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // A contentless index rebuilds every chunk from the source tree, so it
    // cannot be read without one; a materialised index ignores the value the
    // caller passed, so a wrong directory cannot change a result.
    //
    // The tree is resolved once, here, exactly like `sag2.py:203`'s
    // `source_dir.resolve()`: the stored handle then joins absolute paths, so a
    // later `chdir` or symlink retargeting cannot change what it reads and the
    // error messages name the same path the reference would.
    let mut options = options;
    match chunks_layout(&db)? {
        ChunksLayout::Materialised => options.source_dir = None,
        ChunksLayout::Contentless => match options.source_dir.as_deref() {
            None => return Err(OpenError::SourceDirRequired),
            Some(tree) => options.source_dir = Some(resolve(tree)),
        },
    }
    // P-8: on the build path the statistics come from `build()`, which wrote
    // the row from exactly these values; every other path parses the row.
    let statistics = Arc::new(match built_statistics {
        Some(statistics) => statistics,
        None => statistics::load(&db, &stored)?,
    });
    // The pool re-reads the file on every `(data_version, total_changes)`
    // change, so it needs the facts validated here to tell a benign rebuild
    // from one that replaced the corpus under the in-memory statistics.
    let identity = IndexIdentity::new(
        stored.clone(),
        existing.rust_metadata,
        Arc::clone(&statistics),
    );
    drop(db);

    Ok(CorpusIndex::new(
        path.to_owned(),
        stored,
        profile,
        options.source_dir.clone(),
        dictionary,
        statistics,
        QueryPool::new(path, options, identity),
    ))
}

/// Which `chunks` row layout the file carries (`sag2.py:236-252`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunksLayout {
    /// `content`/`full_doc`: the row carries its text.
    Materialised,
    /// `start_char`/`end_char`: the text is rebuilt from the source tree.
    Contentless,
}

/// Whether `chunks` is the materialised or the contentless layout, and the
/// [`OpenError::SourceDirRequired`] that lets a reader pick the right one.
fn chunks_layout(db: &Connection) -> Result<ChunksLayout, OpenError> {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::{
        decide, decide_with_dictionary, Decision, ExistingIndex, Language, OpenError, Profile,
        RebuildPolicy, RebuildReason, RuntimeVersions, ANALYSIS_VERSION_KEY, FORMAT_VERSION,
        MULTILINGUAL_VERSION, REMOVED_MULTILINGUAL_V1, RUNTIME_VERSIONS,
    };

    const MULTILINGUAL: Profile = Profile::Multilingual {
        language: Language::Ja,
    };

    const EXPECTED: &str =
        "[\"corpus\",2200,5,null,\"desktop-sentences-v1\",\"plain-text-default\"]";
    const OTHER: &str = "[\"other\",2200,5,null,\"desktop-sentences-v1\",\"plain-text-default\"]";

    const RUNTIME: RuntimeVersions = RuntimeVersions {
        tokenizer_version: "tokera-1",
        jieba_dict_sha256: "dict-1",
        unicode_version: "15.0.0",
        uca_version: "9.0.0",
        uca_keys_sha256: "uca-1",
        sqlite_version: "3.50.2",
        sag_rank_sha256: "rank-1",
        sag2_rs_version: "0.1.0",
        chunk_policy_version: "desktop-sentences-v1",
    };

    /// The §3.3 v1 key set in the order `check_versions` requires it.
    const V1_KEYS: [&str; 9] = [
        "tokenizer_version",
        "chunk_policy_version",
        "jieba_dict_sha256",
        "unicode_version",
        "uca_version",
        "uca_keys_sha256",
        "sqlite_version",
        "sag_rank_sha256",
        "sag2_rs_version",
    ];

    fn existing(signature: Option<&str>, rust: Option<BTreeMap<String, String>>) -> ExistingIndex {
        ExistingIndex {
            file_exists: true,
            hot_journal: None,
            has_index_tables: true,
            has_metadata_row: signature.is_some(),
            signature: signature.map(str::to_owned),
            rust_metadata: rust,
            tables: ["chunks", "chunk_fts", "source_files"]
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        }
    }

    fn rust_metadata(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn current_metadata() -> BTreeMap<String, String> {
        rust_metadata(&[
            ("format_version", "1"),
            ("analysis", "sag2-zh-v1"),
            ("tokenizer_version", "tokera-1"),
            ("chunk_policy_version", "desktop-sentences-v1"),
            ("jieba_dict_sha256", "dict-1"),
            ("unicode_version", "15.0.0"),
            ("uca_version", "9.0.0"),
            ("uca_keys_sha256", "uca-1"),
            ("sqlite_version", "3.50.2"),
            ("sag_rank_sha256", "rank-1"),
            ("sag2_rs_version", "0.1.0"),
        ])
    }

    /// The metadata of a current multilingual index: the ten design keys plus
    /// `analysis` and `analysis_version`.
    fn multilingual_metadata() -> BTreeMap<String, String> {
        let mut metadata = current_metadata();
        metadata.insert("analysis".to_owned(), MULTILINGUAL.as_str().to_owned());
        metadata.insert(
            ANALYSIS_VERSION_KEY.to_owned(),
            MULTILINGUAL_VERSION.to_owned(),
        );
        metadata
    }

    fn rejection(decision: Decision) -> OpenError {
        match decision {
            Decision::Reject(error) => error,
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    fn is_rebuild(decision: Decision) -> Option<RebuildReason> {
        match decision {
            Decision::Rebuild(reason) => Some(reason),
            other => panic!("expected a rebuild, got {other:?}"),
        }
    }

    fn is_reuse(decision: Decision) {
        assert!(matches!(decision, Decision::Reuse), "got {decision:?}");
    }

    #[test]
    fn missing_file_builds_for_every_policy() {
        let missing = ExistingIndex::default();
        for policy in [
            RebuildPolicy::Strict,
            RebuildPolicy::OnCorpusChange,
            RebuildPolicy::Always,
        ] {
            assert!(matches!(
                decide(policy, &missing, EXPECTED, &RUNTIME, Profile::Sag2ZhV1),
                Decision::Build
            ));
        }
    }

    #[test]
    fn empty_database_builds() {
        let empty = ExistingIndex {
            file_exists: true,
            ..ExistingIndex::default()
        };
        assert!(matches!(
            decide(
                RebuildPolicy::Strict,
                &empty,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1
            ),
            Decision::Build
        ));
    }

    #[test]
    fn foreign_database_is_rejected_unless_always() {
        let foreign = ExistingIndex {
            file_exists: true,
            hot_journal: None,
            has_index_tables: true,
            has_metadata_row: false,
            signature: None,
            rust_metadata: None,
            tables: BTreeSet::from(["chunks".to_owned(), "chunk_fts".to_owned()]),
        };
        assert!(matches!(
            rejection(decide(
                RebuildPolicy::Strict,
                &foreign,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1
            )),
            OpenError::ForeignDatabase
        ));
        assert!(matches!(
            rejection(decide(
                RebuildPolicy::OnCorpusChange,
                &foreign,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1,
            )),
            OpenError::ForeignDatabase
        ));
        assert_eq!(
            is_rebuild(decide(
                RebuildPolicy::Always,
                &foreign,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1
            )),
            Some(RebuildReason::CompiledIn)
        );
    }

    #[test]
    fn hot_journal_rebuilds_before_any_table_or_signature_check() {
        // Every fact the table could otherwise use is stale or wrong; the hot
        // journal alone must decide, because the file on disk is mid-write.
        let hot = ExistingIndex {
            file_exists: true,
            hot_journal: Some(PathBuf::from("index.sqlite-journal")),
            has_index_tables: true,
            has_metadata_row: true,
            signature: Some(OTHER.to_owned()),
            rust_metadata: Some(rust_metadata(&[("format_version", "2")])),
            tables: BTreeSet::new(),
        };
        for policy in [RebuildPolicy::OnCorpusChange, RebuildPolicy::Always] {
            assert_eq!(
                is_rebuild(decide(policy, &hot, EXPECTED, &RUNTIME, Profile::Sag2ZhV1)),
                Some(RebuildReason::HotJournal)
            );
        }
        match rejection(decide(
            RebuildPolicy::Strict,
            &hot,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        )) {
            OpenError::HotJournal { journal } => {
                assert_eq!(journal, PathBuf::from("index.sqlite-journal"))
            }
            other => panic!("unexpected {other}"),
        }
    }

    #[test]
    fn signature_change_rebuilds_or_rejects_by_policy() {
        let changed = existing(Some(OTHER), None);
        match rejection(decide(
            RebuildPolicy::Strict,
            &changed,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        )) {
            OpenError::IndexSignatureMismatch { field } => assert_eq!(field, "fingerprint"),
            other => panic!("unexpected {other}"),
        }
        assert_eq!(
            is_rebuild(decide(
                RebuildPolicy::OnCorpusChange,
                &changed,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1,
            )),
            Some(RebuildReason::SignatureChanged {
                field: "fingerprint"
            })
        );
        assert_eq!(
            is_rebuild(decide(
                RebuildPolicy::Always,
                &changed,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1
            )),
            Some(RebuildReason::SignatureChanged {
                field: "fingerprint"
            })
        );
    }

    #[test]
    fn python_built_index_is_reused_and_always_rebuilds() {
        let python = existing(Some(EXPECTED), None);
        is_reuse(decide(
            RebuildPolicy::Strict,
            &python,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        ));
        is_reuse(decide(
            RebuildPolicy::OnCorpusChange,
            &python,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        ));
        assert_eq!(
            is_rebuild(decide(
                RebuildPolicy::Always,
                &python,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1
            )),
            Some(RebuildReason::CompiledIn)
        );
    }

    #[test]
    fn rust_built_index_is_reused_when_versions_match() {
        let rust = existing(Some(EXPECTED), Some(current_metadata()));
        is_reuse(decide(
            RebuildPolicy::Strict,
            &rust,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        ));
        is_reuse(decide(
            RebuildPolicy::OnCorpusChange,
            &rust,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        ));
    }

    #[test]
    fn unknown_format_version_is_rejected_by_every_policy() {
        for version in ["2", "0", "not-a-number"] {
            let rust = existing(
                Some(EXPECTED),
                Some(rust_metadata(&[("format_version", version)])),
            );
            for policy in [
                RebuildPolicy::Strict,
                RebuildPolicy::OnCorpusChange,
                RebuildPolicy::Always,
            ] {
                match rejection(decide(policy, &rust, EXPECTED, &RUNTIME, Profile::Sag2ZhV1)) {
                    OpenError::UnsupportedIndexVersion { supported, .. } => {
                        assert_eq!(supported, FORMAT_VERSION)
                    }
                    other => panic!("unexpected {other}"),
                }
            }
        }
    }

    #[test]
    fn missing_required_version_keys_are_rejected() {
        for key in std::iter::once("format_version").chain(V1_KEYS) {
            let mut metadata = current_metadata();
            metadata.remove(key);
            let rust = existing(Some(EXPECTED), Some(metadata));
            for policy in [
                RebuildPolicy::Strict,
                RebuildPolicy::OnCorpusChange,
                RebuildPolicy::Always,
            ] {
                match rejection(decide(policy, &rust, EXPECTED, &RUNTIME, Profile::Sag2ZhV1)) {
                    OpenError::MissingVersionKey(field) => assert_eq!(field, key),
                    other => panic!("{key}: unexpected {other}"),
                }
            }
        }
    }

    #[test]
    fn certified_sqlite_version_matches_the_bundled_amalgamation() {
        assert_eq!(RUNTIME_VERSIONS.sqlite_version, crate::sqlite_version());
    }

    #[test]
    fn incompatible_version_is_rejected_by_every_policy() {
        for (key, value) in [
            ("tokenizer_version", "tokera-2"),
            ("chunk_policy_version", "desktop-sentences-v2"),
            ("jieba_dict_sha256", "dict-2"),
            ("unicode_version", "16.0.0"),
            ("uca_version", "10.0.0"),
            ("uca_keys_sha256", "uca-2"),
            ("sqlite_version", "3.50.4"),
            ("sag_rank_sha256", "rank-2"),
            ("sag2_rs_version", "0.2.0"),
        ] {
            let mut metadata = current_metadata();
            metadata.insert(key.to_owned(), value.to_owned());
            let rust = existing(Some(EXPECTED), Some(metadata));
            for policy in [
                RebuildPolicy::Strict,
                RebuildPolicy::OnCorpusChange,
                RebuildPolicy::Always,
            ] {
                match rejection(decide(policy, &rust, EXPECTED, &RUNTIME, Profile::Sag2ZhV1)) {
                    OpenError::IncompatibleIndex { field, .. } => assert_eq!(field, key),
                    other => panic!("unexpected {other}"),
                }
            }
        }
    }

    #[test]
    fn another_analysis_profile_is_rejected_by_every_policy() {
        let rust = existing(Some(EXPECTED), Some(current_metadata()));
        for policy in [
            RebuildPolicy::Strict,
            RebuildPolicy::OnCorpusChange,
            RebuildPolicy::Always,
        ] {
            match rejection(decide(policy, &rust, EXPECTED, &RUNTIME, MULTILINGUAL)) {
                OpenError::AnalysisMismatch { index, expected } => {
                    assert_eq!(index.as_deref(), Some("sag2-zh-v1"));
                    assert_eq!(expected, MULTILINGUAL);
                }
                other => panic!("{policy:?} must refuse, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_multilingual_index_is_reused_only_under_its_own_profile() {
        let rust = existing(Some(EXPECTED), Some(multilingual_metadata()));
        is_reuse(decide(
            RebuildPolicy::Strict,
            &rust,
            EXPECTED,
            &RUNTIME,
            MULTILINGUAL,
        ));
        assert!(matches!(
            rejection(decide(
                RebuildPolicy::Strict,
                &rust,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1
            )),
            OpenError::AnalysisMismatch { .. }
        ));
    }

    #[test]
    fn a_multilingual_index_without_a_pipeline_version_is_stale() {
        // Every index built before the multilingual pipeline was versioned
        // records `analysis` but no `analysis_version`; its tokens came from a
        // tokenizer this build no longer has.
        let mut metadata = current_metadata();
        metadata.insert("analysis".to_owned(), MULTILINGUAL.as_str().to_owned());
        let rust = existing(Some(EXPECTED), Some(metadata));

        let error = rejection(decide(
            RebuildPolicy::Strict,
            &rust,
            EXPECTED,
            &RUNTIME,
            MULTILINGUAL,
        ));
        match &error {
            OpenError::AnalysisVersion { index, runtime } => {
                assert_eq!(*index, None);
                assert_eq!(*runtime, MULTILINGUAL_VERSION);
            }
            other => panic!("unexpected {other}"),
        }
        let message = error.to_string();
        assert!(message.contains("stale by definition"), "{message}");
        assert!(message.contains("rebuild it"), "{message}");

        for policy in [RebuildPolicy::OnCorpusChange, RebuildPolicy::Always] {
            assert_eq!(
                is_rebuild(decide(policy, &rust, EXPECTED, &RUNTIME, MULTILINGUAL)),
                Some(RebuildReason::AnalysisVersionChanged),
                "{policy:?}"
            );
        }
    }

    #[test]
    fn a_bumped_multilingual_pipeline_version_is_stale() {
        // Simulates the next pipeline revision: the recorded value is not this
        // build's constant.
        let mut metadata = multilingual_metadata();
        metadata.insert(ANALYSIS_VERSION_KEY.to_owned(), "ml-0".to_owned());
        let rust = existing(Some(EXPECTED), Some(metadata));

        match rejection(decide(
            RebuildPolicy::Strict,
            &rust,
            EXPECTED,
            &RUNTIME,
            MULTILINGUAL,
        )) {
            OpenError::AnalysisVersion { index, runtime } => {
                assert_eq!(index.as_deref(), Some("ml-0"));
                assert_eq!(runtime, MULTILINGUAL_VERSION);
            }
            other => panic!("unexpected {other}"),
        }
        assert_eq!(
            is_rebuild(decide(
                RebuildPolicy::OnCorpusChange,
                &rust,
                EXPECTED,
                &RUNTIME,
                MULTILINGUAL
            )),
            Some(RebuildReason::AnalysisVersionChanged)
        );
    }

    #[test]
    fn the_reference_profile_ignores_the_pipeline_version() {
        // The default key set is the ten design keys exactly: no
        // `analysis_version` row, and its absence must not stale an index.
        let rust = existing(Some(EXPECTED), Some(current_metadata()));
        is_reuse(decide(
            RebuildPolicy::Strict,
            &rust,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        ));
        // A stray row is an unknown key (design §3.2 rule 4), not a stale one.
        let mut stray = current_metadata();
        stray.insert(ANALYSIS_VERSION_KEY.to_owned(), "ml-0".to_owned());
        is_reuse(decide(
            RebuildPolicy::Strict,
            &existing(Some(EXPECTED), Some(stray)),
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        ));
    }

    #[test]
    fn a_row_without_analysis_is_the_reference_profile() {
        let mut metadata = current_metadata();
        metadata.remove("analysis");
        let rust = existing(Some(EXPECTED), Some(metadata));
        is_reuse(decide(
            RebuildPolicy::Strict,
            &rust,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        ));
        match rejection(decide(
            RebuildPolicy::Strict,
            &rust,
            EXPECTED,
            &RUNTIME,
            MULTILINGUAL,
        )) {
            OpenError::AnalysisMismatch { index, expected } => {
                assert_eq!(index, None);
                assert_eq!(expected, MULTILINGUAL);
            }
            other => panic!("unexpected {other}"),
        }
    }

    #[test]
    fn a_python_index_is_never_read_as_multilingual() {
        let python = existing(Some(EXPECTED), None);
        is_reuse(decide(
            RebuildPolicy::Strict,
            &python,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        ));
        assert!(matches!(
            rejection(decide(
                RebuildPolicy::OnCorpusChange,
                &python,
                EXPECTED,
                &RUNTIME,
                MULTILINGUAL
            )),
            OpenError::AnalysisMismatch { index: None, .. }
        ));
    }

    #[test]
    fn the_removed_language_less_profile_is_never_mapped() {
        let mut metadata = current_metadata();
        metadata.insert("analysis".to_owned(), REMOVED_MULTILINGUAL_V1.to_owned());
        let rust = existing(Some(EXPECTED), Some(metadata));
        for profile in [Profile::Sag2ZhV1, MULTILINGUAL] {
            for policy in [
                RebuildPolicy::Strict,
                RebuildPolicy::OnCorpusChange,
                RebuildPolicy::Always,
            ] {
                let error = rejection(decide(policy, &rust, EXPECTED, &RUNTIME, profile));
                match &error {
                    OpenError::AnalysisMismatch { index, .. } => {
                        assert_eq!(index.as_deref(), Some(REMOVED_MULTILINGUAL_V1))
                    }
                    other => panic!("unexpected {other}"),
                }
                let message = error.to_string();
                assert!(
                    message.contains("rebuild the index with a language profile"),
                    "{message}"
                );
            }
        }
    }

    #[test]
    fn an_analysis_mismatch_wins_over_a_signature_change() {
        // Both the signature and the profile disagree; the profile check runs
        // first, so no policy may treat this as a rebuildable index.
        let changed = existing(Some(OTHER), Some(current_metadata()));
        for policy in [
            RebuildPolicy::Strict,
            RebuildPolicy::OnCorpusChange,
            RebuildPolicy::Always,
        ] {
            match rejection(decide(policy, &changed, EXPECTED, &RUNTIME, MULTILINGUAL)) {
                OpenError::AnalysisMismatch { index, expected } => {
                    assert_eq!(index.as_deref(), Some(Profile::Sag2ZhV1.as_str()));
                    assert_eq!(expected, MULTILINGUAL);
                }
                other => panic!("{policy:?} must refuse by profile, got {other:?}"),
            }
        }

        // Matching profiles keep the signature rules exactly as they were.
        match rejection(decide(
            RebuildPolicy::Strict,
            &changed,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
        )) {
            OpenError::IndexSignatureMismatch { field } => assert_eq!(field, "fingerprint"),
            other => panic!("unexpected {other}"),
        }
        assert_eq!(
            is_rebuild(decide(
                RebuildPolicy::OnCorpusChange,
                &changed,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1
            )),
            Some(RebuildReason::SignatureChanged {
                field: "fingerprint"
            })
        );
    }

    #[test]
    fn an_unknown_analysis_value_is_rejected() {
        let mut metadata = current_metadata();
        metadata.insert("analysis".to_owned(), "sag2-zh-v0".to_owned());
        let rust = existing(Some(EXPECTED), Some(metadata));
        for profile in [Profile::Sag2ZhV1, MULTILINGUAL] {
            match rejection(decide(
                RebuildPolicy::Always,
                &rust,
                EXPECTED,
                &RUNTIME,
                profile,
            )) {
                OpenError::AnalysisMismatch { index, .. } => {
                    assert_eq!(index.as_deref(), Some("sag2-zh-v0"))
                }
                other => panic!("unexpected {other}"),
            }
        }
    }

    /// A `multilingual-v1-ja` index with `analysis_dict` set to `dictionary`.
    fn dictionary_index(dictionary: &str) -> ExistingIndex {
        let mut metadata = current_metadata();
        metadata.insert(
            "analysis".to_owned(),
            Profile::Multilingual {
                language: Language::Ja,
            }
            .as_str()
            .to_owned(),
        );
        metadata.insert(
            ANALYSIS_VERSION_KEY.to_owned(),
            MULTILINGUAL_VERSION.to_owned(),
        );
        metadata.insert(
            crate::open::ANALYSIS_DICT_KEY.to_owned(),
            dictionary.to_owned(),
        );
        existing(Some(EXPECTED), Some(metadata))
    }

    #[test]
    fn the_same_dictionary_is_reused() {
        const FINGERPRINT: &str =
            "0000000000000000000000000000000000000000000000000000000000000001";
        let index = dictionary_index(FINGERPRINT);
        for policy in [RebuildPolicy::Strict, RebuildPolicy::OnCorpusChange] {
            is_reuse(decide_with_dictionary(
                policy,
                &index,
                EXPECTED,
                &RUNTIME,
                MULTILINGUAL,
                Some(FINGERPRINT),
            ));
        }
    }

    #[test]
    fn a_different_dictionary_is_rejected_under_every_policy() {
        const STORED: &str = "0000000000000000000000000000000000000000000000000000000000000001";
        const RESOLVED: &str = "0000000000000000000000000000000000000000000000000000000000000002";
        let index = dictionary_index(STORED);
        for policy in [
            RebuildPolicy::Strict,
            RebuildPolicy::OnCorpusChange,
            // Even an explicit rebuild must not replace the token stream the
            // index was built for.
            RebuildPolicy::Always,
        ] {
            match rejection(decide_with_dictionary(
                policy,
                &index,
                EXPECTED,
                &RUNTIME,
                MULTILINGUAL,
                Some(RESOLVED),
            )) {
                OpenError::IncompatibleIndex {
                    field,
                    index,
                    runtime,
                } => {
                    assert_eq!(field, crate::open::ANALYSIS_DICT_KEY);
                    assert_eq!(index, STORED);
                    assert_eq!(runtime, RESOLVED);
                }
                other => panic!("{policy:?} must refuse by dictionary, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_none_row_never_matches_a_dictionary() {
        // The stored value is a fingerprint, the caller resolved none: refuse.
        let mut reference = current_metadata();
        reference.insert(
            crate::open::ANALYSIS_DICT_KEY.to_owned(),
            "00000000000000000000000000000000000000000000000000000000000000ff".to_owned(),
        );
        let index = existing(Some(EXPECTED), Some(reference));
        assert!(matches!(
            rejection(decide_with_dictionary(
                RebuildPolicy::Strict,
                &index,
                EXPECTED,
                &RUNTIME,
                Profile::Sag2ZhV1,
                None,
            )),
            OpenError::IncompatibleIndex {
                field: crate::open::ANALYSIS_DICT_KEY,
                ..
            }
        ));

        // The stored value is `none`, the caller resolved a fingerprint: refuse.
        let ja = {
            let mut metadata = current_metadata();
            metadata.insert("analysis".to_owned(), MULTILINGUAL.as_str().to_owned());
            metadata.insert(
                ANALYSIS_VERSION_KEY.to_owned(),
                MULTILINGUAL_VERSION.to_owned(),
            );
            metadata.insert(
                crate::open::ANALYSIS_DICT_KEY.to_owned(),
                crate::open::ANALYSIS_DICT_NONE.to_owned(),
            );
            existing(Some(EXPECTED), Some(metadata))
        };
        assert!(matches!(
            rejection(decide_with_dictionary(
                RebuildPolicy::Always,
                &ja,
                EXPECTED,
                &RUNTIME,
                MULTILINGUAL,
                Some("00000000000000000000000000000000000000000000000000000000000000aa"),
            )),
            OpenError::IncompatibleIndex {
                field: crate::open::ANALYSIS_DICT_KEY,
                ..
            }
        ));
        // The sentinel is not a hash, so `none` can never equal a fingerprint.
        assert_ne!(crate::open::ANALYSIS_DICT_NONE.len(), 64);
    }

    #[test]
    fn a_legacy_row_without_the_key_is_none() {
        // Every index built before the dictionary profiles has no
        // `analysis_dict` row; that is `none`, not a fingerprint.
        let rust = existing(Some(EXPECTED), Some(current_metadata()));
        is_reuse(decide_with_dictionary(
            RebuildPolicy::Strict,
            &rust,
            EXPECTED,
            &RUNTIME,
            Profile::Sag2ZhV1,
            None,
        ));
        // A dictionary profile cannot read it: the missing row is `none`.
        let ja = existing(Some(EXPECTED), Some(multilingual_metadata()));
        assert!(matches!(
            rejection(decide_with_dictionary(
                RebuildPolicy::Always,
                &ja,
                EXPECTED,
                &RUNTIME,
                MULTILINGUAL,
                Some("00000000000000000000000000000000000000000000000000000000000000aa"),
            )),
            OpenError::IncompatibleIndex {
                field: crate::open::ANALYSIS_DICT_KEY,
                ..
            }
        ));
    }
}
