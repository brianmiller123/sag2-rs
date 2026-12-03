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

mod decide;
mod error;
mod forensics;
mod options;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use sag2_core::{DictionaryAnalysis, Profile};

use crate::build::{self, Document};
use crate::pool::{QueryOptions, QueryPool};
use crate::signature::{changed_field, resolve, signature_with, CHUNK_POLICY};
use crate::statistics::{self, Statistics};
use crate::CorpusIndex;

pub(crate) use decide::check_versions;
use decide::{check_analysis, check_dictionary};
pub use decide::{
    decide, decide_with_dictionary, Decision, OpenAction, OpenOutcome, RebuildReason,
};
pub use error::OpenError;
pub(crate) use forensics::has_contentless_delete;
use forensics::rust_metadata_rows;
pub(crate) use forensics::{chunks_layout, ownership, ChunksLayout, Ownership};
pub(crate) use forensics::{hot_journal_beside, refuse_wal, wal_beside_message, wal_mode_message};
pub use forensics::{inspect, ExistingIndex};
pub use options::{default_index_workers, IndexOptions, RebuildPolicy};

/// `rust_index_metadata.format_version` this build reads and writes.
pub const FORMAT_VERSION: i64 = 1;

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
    let expected = signature_with(
        fingerprint,
        options.chunk_chars,
        options.source_dir.as_deref(),
        options.chunk_profile,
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
    if matches!(decision, Decision::Reuse) {
        match ownership(path, &existing)? {
            Ownership::Drift(tables) => return Err(OpenError::SchemaDrift { tables }),
            // A foreign file is only read here; the builder refuses to write it
            // unless `force` accepts it, so no incremental upgrade applies.
            Ownership::Foreign(_) => {}
            Ownership::Owned => {
                decision = require_incremental_schema(options, &existing, decision)?;
            }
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
        Self::open_impl(path, corpus, fingerprint, options, false)
    }

    /// [`open`](Self::open), rebuilding through [`build_swap`](crate::build_swap)
    /// instead of the in-place builder.
    ///
    /// The open decision table, the statistics and the returned
    /// [`OpenOutcome`] are the ones [`open`](Self::open) produces; only a
    /// writing decision (`Built` or `Rebuilt`) changes shape.  The replacement
    /// is built at a `.<name>.tmp-<pid>-<n>` sibling and installed with one
    /// `rename(2)`, so the destination is never mid-write: a concurrent
    /// read-only open either sees the previous artifact or the new one, never
    /// a hot journal.
    ///
    /// An already-open handle keeps its descriptor on the old inode and keeps
    /// serving the old corpus after the swap (no `IndexReplaced`); a handle
    /// opened afterwards sees the new corpus.  [`build_swap`](crate::build_swap)
    /// documents the failure, temp-cleanup and Windows limitations in full.
    ///
    /// A destination whose rollback journal is already hot is rebuilt in place
    /// (the writable open is what recovers it); `--swap` therefore cannot make
    /// that one recovery atomic, but it keeps the rebuild policy working.
    pub fn open_swap(
        path: &Path,
        corpus: &[Document<'_>],
        fingerprint: &str,
        options: IndexOptions,
    ) -> Result<(Self, OpenOutcome), OpenError> {
        Self::open_impl(path, corpus, fingerprint, options, true)
    }

    fn open_impl(
        path: &Path,
        corpus: &[Document<'_>],
        fingerprint: &str,
        options: IndexOptions,
        swap: bool,
    ) -> Result<(Self, OpenOutcome), OpenError> {
        options.validate()?;
        let dictionary =
            DictionaryAnalysis::resolve(options.profile, options.dictionary_dir.as_deref())?
                .map(Arc::new);
        let expected = signature_with(
            fingerprint,
            options.chunk_chars,
            options.source_dir.as_deref(),
            options.chunk_profile,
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
                // The signature cannot see the FTS5 options, so an equal
                // signature does not prove the file is updatable.  A requested
                // incremental build replaces a non-deletable table; a foreign
                // file is only read under `Reuse`, and writing it still needs
                // `force`.
                Ownership::Owned => {
                    decision = require_incremental_schema(&options, &existing, decision)?;
                }
                Ownership::Foreign(_) | Ownership::Drift(_) => {}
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
                Some(build_index(
                    path,
                    corpus,
                    fingerprint,
                    &options,
                    dictionary.as_deref(),
                    swap,
                )?),
            ),
            Decision::Rebuild(reason) => (
                OpenOutcome {
                    action: OpenAction::Rebuilt,
                    rebuilt: Some(reason),
                },
                Some(build_index(
                    path,
                    corpus,
                    fingerprint,
                    &options,
                    dictionary.as_deref(),
                    swap,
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

/// Turn a `Reuse` decision into the rebuild the incremental option needs.
///
/// `IndexOptions::incremental` is not part of `metadata.signature`, so a
/// contentless index built without it has an equal signature.  The FTS5 table
/// is where the difference lives: only `contentless_delete=1` lets the update
/// delete a document's rows by rowid.  A `Reuse` of a file whose `chunk_fts`
/// lacks that option is therefore a rebuild — the only way to change a virtual
/// table's options — when the policy allows writing.  `Strict` reports the
/// mismatch as [`OpenError::SchemaDrift`] naming the table.
///
/// A missing file, a fresh build and any decision the table already made
/// (`Build`, another `Rebuild`, `Reject`) pass through unchanged.
fn require_incremental_schema(
    options: &IndexOptions,
    existing: &ExistingIndex,
    decision: Decision,
) -> Result<Decision, OpenError> {
    if !options.incremental || !matches!(decision, Decision::Reuse) {
        return Ok(decision);
    }
    if existing
        .chunk_fts_sql
        .as_deref()
        .is_some_and(has_contentless_delete)
    {
        return Ok(decision);
    }
    match options.rebuild {
        RebuildPolicy::Strict => Err(OpenError::SchemaDrift {
            tables: vec!["chunk_fts".to_owned()],
        }),
        RebuildPolicy::OnCorpusChange | RebuildPolicy::Always => {
            Ok(Decision::Rebuild(RebuildReason::IncrementalSchema))
        }
    }
}

/// Build the index a writing open decision chose, in place or by swap.
fn build_index(
    path: &Path,
    corpus: &[Document<'_>],
    fingerprint: &str,
    options: &IndexOptions,
    dictionary: Option<&DictionaryAnalysis>,
    swap: bool,
) -> Result<Statistics, OpenError> {
    if swap {
        Ok(build::build_swap(
            path,
            corpus,
            fingerprint,
            options,
            &RUNTIME_VERSIONS,
            dictionary,
        )?)
    } else {
        Ok(build::build(
            path,
            corpus,
            fingerprint,
            options,
            &RUNTIME_VERSIONS,
            dictionary,
        )?)
    }
}

/// Open `path` read-only, verifying that it was built for `expected_signature`
/// and `profile`.
///
/// This entry point resolves no dictionary, so a Japanese `profile` fails with
/// [`OpenError::Analysis`] wrapping
/// [`AnalysisError::DictionaryMissing`](crate::AnalysisError::DictionaryMissing).  Use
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

#[cfg(test)]
mod tests {
    use super::RUNTIME_VERSIONS;

    #[test]
    fn certified_sqlite_version_matches_the_bundled_amalgamation() {
        assert_eq!(RUNTIME_VERSIONS.sqlite_version, crate::sqlite_version());
    }
}
