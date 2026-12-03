//! The options vocabulary of an open: how hard it may rebuild ([`RebuildPolicy`]),
//! how many workers it may use ([`default_index_workers`]) and [`IndexOptions`].

use std::path::PathBuf;

use sag2_core::{ChunkProfile, Profile, DEFAULT_CHUNK_CHARS};

use crate::build::BuildError;

use super::error::OpenError;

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

/// Options for [`open`](crate::open).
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
    /// Opt-in chunking strategies ([`sag2_core::ChunkProfile`]).
    ///
    /// [`ChunkProfile::DEFAULT`](sag2_core::ChunkProfile::DEFAULT) is the
    /// certified `chunking.py` layout.  Any other value is encoded in
    /// `metadata.signature`'s `chunk_policy` field, so an index built with one
    /// is never mistaken for the reference layout.
    pub chunk_profile: ChunkProfile,
    /// The lindera dictionary directory a Japanese `profile` needs.
    ///
    /// The directory holds a compiled ipadic (`metadata.json`, `char_def.bin`,
    /// `unk.bin`, `matrix.mtx`, `dict.trie`, `dict.valsidx`, `dict.vals`,
    /// `dict.wordsidx`, `dict.words`).  It is loaded once per open and its
    /// fingerprint is recorded as `rust_index_metadata.analysis_dict`.  A
    /// Japanese profile without it fails closed
    /// ([`AnalysisError::DictionaryMissing`](crate::AnalysisError::DictionaryMissing));
    /// every other profile has no dictionary to read and refuses one
    /// ([`AnalysisError::DictionaryUnused`](crate::AnalysisError::DictionaryUnused)).
    ///
    /// Requires the `lindera` feature; without it such a profile is
    /// [`AnalysisError::DictionaryUnsupported`](crate::AnalysisError::DictionaryUnsupported).
    pub dictionary_dir: Option<PathBuf>,
    /// Build the opt-in incremental schema.
    ///
    /// When the build is contentless ([`Self::source_dir`] is `Some`), this
    /// creates `chunk_fts` with `contentless_delete=1`, so a row's FTS entry
    /// can be deleted by rowid.  That is the precondition for
    /// [`update_from_directory`](crate::update_from_directory), which deletes
    /// and re-inserts only the documents a directory delta changes.
    ///
    /// The option selects the **schema a build creates**; it is not part of
    /// `metadata.signature`, so a default build and an incremental build of the
    /// same corpus have the same signature and read back identically.  Because
    /// the signature cannot see the FTS5 options, a reuse decision inspects the
    /// stored `chunk_fts` DDL: when this flag is set and the table lacks
    /// `contentless_delete=1`, the decision becomes a rebuild that recreates
    /// the table (reported as
    /// [`RebuildReason::IncrementalSchema`](crate::RebuildReason::IncrementalSchema))
    /// under [`RebuildPolicy::OnCorpusChange`] and
    /// [`RebuildPolicy::Always`]; [`RebuildPolicy::Strict`] reports
    /// [`OpenError::SchemaDrift`](crate::OpenError::SchemaDrift) instead of
    /// writing.  The rebuilt artifact is updatable; without the rebuild (or on
    /// a default build) `update` refuses the old table.  A build with this set
    /// and no `source_dir` is refused
    /// ([`BuildError::IncrementalNeedsSourceDir`](crate::BuildError::IncrementalNeedsSourceDir)):
    /// the materialised layout stores its text and does not need a
    /// per-document delete.
    pub incremental: bool,
    /// How hard the open may try to make the index match the corpus.
    pub rebuild: RebuildPolicy,
    /// Build inside a database this build does not own (`--force`).
    ///
    /// [`CorpusIndex::open`](crate::CorpusIndex::open) refuses to create the sag2 tables
    /// in an existing SQLite file whose tables are not part of the sag2 schema: a mistyped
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
    pub(super) fn validate(&self) -> Result<(), OpenError> {
        if self.chunk_chars < sag2_core::MIN_CHUNK_CHARS {
            return Err(OpenError::Build(BuildError::Chunk(
                sag2_core::ChunkError::TargetTooSmall {
                    target: self.chunk_chars,
                },
            )));
        }
        if self.incremental && self.source_dir.is_none() {
            return Err(OpenError::Build(BuildError::IncrementalNeedsSourceDir));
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
            chunk_profile: ChunkProfile::DEFAULT,
            dictionary_dir: None,
            incremental: false,
            rebuild: RebuildPolicy::Strict,
            force: false,
        }
    }
}
