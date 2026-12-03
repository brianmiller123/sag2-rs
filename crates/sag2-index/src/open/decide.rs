//! The §3.4 decision table over what the forensics read, and the vocabulary that
//! reports its decision.

use std::collections::BTreeMap;

use sag2_core::Profile;

use crate::signature::changed_field;

use super::error::OpenError;
use super::forensics::ExistingIndex;
use super::options::RebuildPolicy;
use super::{
    RuntimeVersions, ANALYSIS_DICT_KEY, ANALYSIS_DICT_NONE, ANALYSIS_VERSION_KEY, FORMAT_VERSION,
    MULTILINGUAL_VERSION,
};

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
    /// The caller asked for [`IndexOptions::incremental`], but the existing
    /// `chunk_fts` was created without `contentless_delete=1`, so its rows
    /// cannot be deleted by rowid and the index cannot be updated per document.
    ///
    /// The flag is not part of `metadata.signature`, so a contentless index
    /// built without it has the same signature and would otherwise be reused.
    /// The rebuild recreates `chunk_fts` with the deletable schema, which is the
    /// only way to change a virtual table's options; `Strict` reports
    /// [`OpenError::SchemaDrift`] instead.
    IncrementalSchema,
}

/// The observable outcome of [`open`](crate::open).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOutcome {
    /// What happened to the file.
    pub action: OpenAction,
    /// Why it was rebuilt, when it was.
    pub rebuilt: Option<RebuildReason>,
}

impl OpenOutcome {
    pub(super) fn reused() -> Self {
        OpenOutcome {
            action: OpenAction::Reused,
            rebuilt: None,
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
/// `dictionary` is the
/// [`DictionaryAnalysis::fingerprint`](crate::DictionaryAnalysis::fingerprint) of the
/// directory the profile was resolved with, or `None` for a dictionary-free profile.
/// An index recorded with another dictionary is refused under every [`RebuildPolicy`],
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
pub(super) fn check_analysis(stored: Option<&str>, profile: Profile) -> Result<(), OpenError> {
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
pub(super) fn check_dictionary(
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

pub(crate) fn check_versions(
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use sag2_core::{analysis::REMOVED_MULTILINGUAL_V1, Language, Profile};

    use super::{decide, decide_with_dictionary, Decision, RebuildReason};
    use crate::open::{
        ExistingIndex, OpenError, RebuildPolicy, RuntimeVersions, ANALYSIS_VERSION_KEY,
        FORMAT_VERSION, MULTILINGUAL_VERSION,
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
            chunk_fts_sql: None,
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
            chunk_fts_sql: None,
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
            chunk_fts_sql: None,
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
