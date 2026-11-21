//! `retrieve_expansion` with no candidates is a no-op, not a query error.
//!
//! With an empty term list the hop's `ranking` expression degenerates to
//! `" OR (<expression>)"`.  Nothing retrieves against it and the interleave
//! selects nothing, so the call must return `Ok(([], []))` without ever running
//! a `MATCH` on that expression.  Priming the hop's statistics unconditionally
//! (the removed `QueryPool::prime_stats`) ran `SAG_STATS_SQL` against it, which
//! FTS5 rejects, turning the call into `ExpansionError::Query`.

use std::collections::BTreeSet;

use sag2_index::{CorpusIndex, Document, IndexOptions, Profile, RebuildPolicy};

fn build() -> (tempfile::TempDir, CorpusIndex) {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let corpus = [Document {
        title: "Anchor",
        text: "the anchor document with words",
        path: None,
        idx: sag2_index::DocumentIdx::Absent,
    }];
    let (index, _) = CorpusIndex::open(
        &path,
        &corpus,
        "fixture",
        IndexOptions {
            profile: Profile::Sag2ZhV1,
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the fixture index");
    (directory, index)
}

#[test]
fn no_candidates_returns_an_empty_success() {
    let (_directory, index) = build();
    let (hits, queries) = index
        .retrieve_expansion("\"anchor\"", &[], &BTreeSet::new(), 10)
        .expect("an empty hop is a no-op");
    assert!(hits.is_empty(), "no terms, no hits");
    assert!(queries.is_empty(), "no terms, no per-term records");
}
