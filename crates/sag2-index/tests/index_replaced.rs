//! A live index must never pair one corpus's rows with another's statistics
//! (audit 2026-11-21, F1).
//!
//! The reader pool notices writes through `(data_version, total_changes)`, but
//! it used to clear only the ranking and `sag_stats` caches.  Rebuild the same
//! path from another corpus and the next query read corpus B's
//! `chunks`/`chunk_fts` rows while `statistics`, `frequencies` and the
//! alias/title-phrase maps still described corpus A: IDFs, expansion terms and
//! name grounding were silently wrong and nothing failed.  Every read now
//! re-checks the signature, provenance and statistics this handle validated at
//! open and refuses a changed file instead of mixing.

use std::collections::BTreeSet;

use sag2_index::{
    CorpusIndex, Document, IndexOptions, OpenAction, OpenError, QueryError, RebuildPolicy,
};

/// Three documents, every one containing `alpha`: the fixture query matches.
const A: &[(&str, &str)] = &[
    ("Alpha", "alpha beta gamma delta"),
    ("Beta", "alpha alpha beta gamma"),
    ("Gamma", "beta gamma delta alpha"),
];

/// Four documents, none containing `alpha`, so a mixed result is not merely a
/// different score but a different corpus.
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
            idx: None,
        })
        .collect()
}

fn options(rebuild: RebuildPolicy) -> IndexOptions {
    IndexOptions {
        rebuild,
        ..IndexOptions::default()
    }
}

#[test]
fn a_rebuilt_file_is_refused_instead_of_mixing_the_statistics() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let a = documents(A);
    let (handle, _) = CorpusIndex::open(&path, &a, "corpus-a", options(RebuildPolicy::Always))
        .expect("build corpus A");
    let before = handle
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("corpus A answers");
    assert!(
        !before.is_empty(),
        "the fixture expression must match corpus A"
    );
    assert_eq!(handle.statistics().total, 3, "corpus A has three chunks");

    let b = documents(B);
    let (rebuilt, outcome) =
        CorpusIndex::open(&path, &b, "corpus-b", options(RebuildPolicy::Always))
            .expect("rebuild corpus B in place");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    drop(rebuilt);

    // Before the fix this answered `Ok` from corpus B's `chunk_fts` rows
    // scored with corpus A's `statistics.total`, `frequencies` and
    // `diversity_idf` (and `statistics()` kept reporting 3 while the file held
    // 4 documents).
    match handle.retrieve("\"alpha\"", &BTreeSet::new(), 10, None) {
        Err(QueryError::IndexReplaced { field }) => assert_eq!(
            field, "fingerprint",
            "the signature names the corpus that changed"
        ),
        Ok(hits) => panic!("a rebuilt file must not answer from the old handle: {hits:?}"),
        Err(other) => panic!("unexpected error: {other}"),
    }

    // The readers that touch the file without ranking are refused too: this
    // term is absent from corpus A's memo, so it probes the rebuilt file.
    match handle.frequency("epsilon") {
        Err(QueryError::IndexReplaced { .. }) => {}
        other => panic!("frequency must not read the rebuilt file: {other:?}"),
    }
    match handle.has_match("\"epsilon\"", &BTreeSet::new()) {
        Err(QueryError::IndexReplaced { .. }) => {}
        other => panic!("has_match must not read the rebuilt file: {other:?}"),
    }

    // The refusal is about the stale handle, not the file: a fresh open serves
    // corpus B.
    let fresh = sag2_index::open_recorded(&path, None, Default::default())
        .expect("the rebuilt file is a valid index");
    assert_eq!(fresh.statistics().total, 4, "corpus B has four chunks");
    assert!(!fresh
        .retrieve("\"epsilon\"", &BTreeSet::new(), 10, None)
        .expect("corpus B answers")
        .is_empty());
}

#[test]
fn a_cold_handle_refuses_a_file_rebuilt_before_its_first_query() {
    // `CorpusIndex::open` returns with the pool cold ("a build never queries"),
    // so a rebuild before the first query is the same staleness reached through
    // `Reader::open` instead of `refresh_epoch`.
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let a = documents(A);
    let (handle, _) = CorpusIndex::open(&path, &a, "corpus-a", options(RebuildPolicy::Always))
        .expect("build corpus A");
    let b = documents(B);
    let (rebuilt, _) = CorpusIndex::open(&path, &b, "corpus-b", options(RebuildPolicy::Always))
        .expect("rebuild corpus B in place");
    drop(rebuilt);

    match handle.retrieve("\"alpha\"", &BTreeSet::new(), 10, None) {
        Err(QueryError::Pool(OpenError::IndexReplaced { field })) => {
            assert_eq!(field, "fingerprint")
        }
        other => panic!("a cold handle must verify the file it opens: {other:?}"),
    }
}

#[test]
fn an_identical_rebuild_keeps_answering_the_same_rows() {
    // The identity check must not turn a benign rebuild into a refusal: the
    // same corpus at the same path produces the same signature, provenance and
    // statistics, so the handle keeps serving its own (still correct) state.
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let a = documents(A);
    let (handle, _) = CorpusIndex::open(&path, &a, "corpus-a", options(RebuildPolicy::Always))
        .expect("build corpus A");
    let before = handle
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("corpus A answers");
    assert!(!before.is_empty(), "the fixture expression must match");

    let (rebuilt, outcome) =
        CorpusIndex::open(&path, &a, "corpus-a", options(RebuildPolicy::Always))
            .expect("rebuild the same corpus in place");
    assert_eq!(outcome.action, OpenAction::Rebuilt);
    drop(rebuilt);

    let after = handle
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("an unchanged identity is not a refusal");
    assert_eq!(after, before, "the identical rebuild changes no answer");
}
