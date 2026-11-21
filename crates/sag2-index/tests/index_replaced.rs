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
//!
//! The refusal is latched on the pool and the epoch is committed only with a
//! verdict, so the tests below read **every** public entry point twice on a
//! single-connection pool: the first call observes the replacement, the second
//! proves the guard is still armed.  A one-shot fix passes the first call and
//! fails the second — which is exactly the defect this file now pins.

use std::collections::BTreeSet;

use rusqlite::Connection;
use sag2_index::{
    open_recorded, CorpusIndex, Document, ExpansionError, IndexOptions, OpenAction, OpenError,
    QueryError, QueryOptions, RebuildPolicy, Seed,
};

/// Three documents, every one containing `alpha`: the fixture query matches.
///
/// The first title is accented so the corpus has one alias (`muller` →
/// `müller`): a name repair is the one query-side path whose output depends on
/// the open-time statistics, and it is what `match_query` below exercises.
const A: &[(&str, &str)] = &[
    ("Müller", "alpha beta gamma delta"),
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
            idx: sag2_index::DocumentIdx::Absent,
        })
        .collect()
}

fn options(rebuild: RebuildPolicy) -> IndexOptions {
    IndexOptions {
        rebuild,
        ..IndexOptions::default()
    }
}

/// One read connection: every call lands on the same reader, so a refusal that
/// is not latched is visible on the second call instead of hidden by the
/// round-robin (`QueryPool::next_reader`).
fn one_worker() -> QueryOptions {
    QueryOptions {
        workers: 1,
        ..QueryOptions::default()
    }
}

/// Assert a `QueryError` entry point answered with the latched refusal.
fn assert_refused<T: std::fmt::Debug>(entry: &str, round: u32, result: Result<T, QueryError>) {
    match result {
        Err(QueryError::IndexReplaced { field }) => {
            assert_eq!(field, "fingerprint", "{entry} round {round}")
        }
        other => panic!("{entry} round {round}: the rebuilt file must be refused, got {other:?}"),
    }
}

/// Assert an `ExpansionError` entry point answered with the latched refusal.
fn assert_expansion_refused<T: std::fmt::Debug>(
    entry: &str,
    round: u32,
    result: Result<T, ExpansionError>,
) {
    match result {
        Err(ExpansionError::Query(QueryError::IndexReplaced { field })) => {
            assert_eq!(field, "fingerprint", "{entry} round {round}")
        }
        other => panic!("{entry} round {round}: the rebuilt file must be refused, got {other:?}"),
    }
}

#[test]
fn a_rebuilt_file_is_refused_instead_of_mixing_the_statistics() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let a = documents(A);
    let (built, _) = CorpusIndex::open(&path, &a, "corpus-a", options(RebuildPolicy::Always))
        .expect("build corpus A");
    drop(built);

    // The handle that goes stale is this read-only open, on one connection.
    let handle = open_recorded(&path, None, one_worker()).expect("open corpus A");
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

    let seeds = [Seed {
        document_id: 1,
        jev_score: 1.0,
        content: "alpha beta gamma delta".to_owned(),
    }];

    // Every public read entry point, twice.  Before the latch the first call
    // after the rebuild was refused and the second answered `Ok` from corpus
    // B's rows scored with corpus A's `statistics.total`, `frequencies` and
    // `diversity_idf`.
    for round in 1..=2 {
        assert_refused(
            "retrieve",
            round,
            handle.retrieve("\"alpha\"", &BTreeSet::new(), 10, None),
        );
        assert_expansion_refused(
            "expansion_terms",
            round,
            handle.expansion_terms("alpha", &seeds, 10),
        );
        assert_expansion_refused(
            "retrieve_expansion",
            round,
            handle.retrieve_expansion("\"alpha\"", &[], &BTreeSet::new(), 10),
        );
        // A term corpus A's memo already holds: it used to answer `Ok` without
        // touching the pool at all.
        assert_refused("frequency(memo)", round, handle.frequency("alpha"));
        // A term the memo does not hold: the probe reads the rebuilt file.
        assert_refused("frequency(probe)", round, handle.frequency("epsilon"));
        assert_refused(
            "has_match",
            round,
            handle.has_match("\"epsilon\"", &BTreeSet::new()),
        );
        // The alias table is an open-time fact; a text that contains an alias
        // (`muller` → `müller`) makes the repair depend on the corpus, so it
        // must not be applied to the replaced file.
        assert_expansion_refused("match_query", round, handle.match_query("muller"));
    }

    // The refusal is about the stale handle, not the file: a fresh open serves
    // corpus B.
    let fresh =
        open_recorded(&path, None, one_worker()).expect("the rebuilt file is a valid index");
    assert_eq!(fresh.statistics().total, 4, "corpus B has four chunks");
    assert!(!fresh
        .retrieve("\"epsilon\"", &BTreeSet::new(), 10, None)
        .expect("corpus B answers")
        .is_empty());
}

#[test]
fn an_unreadable_identity_keeps_the_guard_armed() {
    // The epoch is committed only with a verdict: a commit whose identity
    // cannot be read (here the other writer dropped the `metadata` table) must
    // surface a typed error and must not disable the check for later calls.
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let a = documents(A);
    let (built, _) = CorpusIndex::open(&path, &a, "corpus-a", options(RebuildPolicy::Always))
        .expect("build corpus A");
    drop(built);
    let handle = open_recorded(&path, None, one_worker()).expect("open corpus A");
    assert!(!handle
        .retrieve("\"alpha\"", &BTreeSet::new(), 10, None)
        .expect("corpus A answers")
        .is_empty());

    {
        let writer = Connection::open(&path).expect("open for the breaking write");
        writer
            .execute_batch("DROP TABLE metadata")
            .expect("drop the identity table");
    }

    match handle.retrieve("\"alpha\"", &BTreeSet::new(), 10, None) {
        Err(QueryError::IndexUnreadable { .. }) => {}
        other => panic!("an unreadable identity is a typed refusal, got {other:?}"),
    }
    // The memo is behind the same guard, and the second call re-checks instead
    // of trusting an epoch a failed verdict would have committed.
    match handle.frequency("alpha") {
        Err(QueryError::IndexUnreadable { .. }) => {}
        other => panic!("the guard must stay armed after a failed verdict, got {other:?}"),
    }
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
    // The cold path stays cold on failure, so a second call re-runs the open
    // and refuses again instead of serving the file.
    match handle.retrieve("\"alpha\"", &BTreeSet::new(), 10, None) {
        Err(QueryError::Pool(OpenError::IndexReplaced { .. })) => {}
        other => panic!("a cold handle stays refused: {other:?}"),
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
    // An unchanged identity commits the new epoch, so the next calls are not
    // refusals either.
    assert!(handle.frequency("alpha").expect("the memo answers") > 0);
    assert!(handle
        .has_match("\"alpha\"", &BTreeSet::new())
        .expect("the rebuilt file answers"));
}
