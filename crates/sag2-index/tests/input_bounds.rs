//! Inputs no build or read can honour are refused with a typed error
//! (audit 2026-11-21, F2/F6/F7).
//!
//! * a chunk target below two characters is the reference `ValueError`
//!   (`chunking.py:66`); the library reports it and touches no file;
//! * a directory where an index file belongs has its own cause — SQLite's
//!   `disk I/O error` names neither the path's shape nor a fix;
//! * a `usize` limit above `i64::MAX` must stay a bounded request: SQLite binds
//!   a signed `LIMIT`, so wrapping turns it negative ("no limit") and the
//!   expansion interleave has no reachable end.

use std::collections::BTreeSet;

use sag2_index::{
    inspect, open_recorded, BuildError, ChunkError, CorpusIndex, Document, DocumentIdx,
    IndexOptions, OpenError, Profile, QueryOptions, RebuildPolicy, Seed,
};

fn documents() -> Vec<Document<'static>> {
    vec![
        Document {
            title: "Anchor",
            text: "the anchor document with words",
            path: None,
            idx: DocumentIdx::Absent,
        },
        Document {
            title: "Birthplace",
            text: "another document about the anchor",
            path: None,
            idx: DocumentIdx::Absent,
        },
    ]
}

fn build() -> (tempfile::TempDir, CorpusIndex) {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (index, _) = CorpusIndex::open(
        &path,
        &documents(),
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
fn a_chunk_target_below_two_is_an_error_and_creates_nothing() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let error = CorpusIndex::open(
        &path,
        &documents(),
        "fixture",
        IndexOptions {
            chunk_chars: 1,
            profile: Profile::Sag2ZhV1,
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect_err("chunking.py:66 rejects a target below two");
    assert!(
        matches!(
            error,
            OpenError::Build(BuildError::Chunk(ChunkError::TargetTooSmall { target: 1 }))
        ),
        "the refusal must be the typed chunk error, got {error:?}"
    );
    assert!(
        !path.exists(),
        "a rejected option must be decided before the output file is created"
    );

    // The free `open` entry point validates the same options.
    let error = sag2_index::open(
        &path,
        &IndexOptions {
            chunk_chars: 0,
            ..IndexOptions::default()
        },
        "fixture",
    )
    .expect_err("a zero target is rejected before the file is read");
    assert!(
        matches!(
            error,
            OpenError::Build(BuildError::Chunk(ChunkError::TargetTooSmall { target: 0 }))
        ),
        "{error:?}"
    );
}

#[test]
fn a_directory_is_reported_as_a_directory() {
    let directory = tempfile::tempdir().expect("temp dir");
    for error in [
        CorpusIndex::open(
            directory.path(),
            &documents(),
            "fixture",
            IndexOptions::default(),
        )
        .expect_err("a directory is not an index file"),
        open_recorded(directory.path(), None, QueryOptions::default())
            .expect_err("a directory is not an index file"),
        inspect(directory.path()).expect_err("a directory has no index facts"),
    ] {
        assert!(
            matches!(&error, OpenError::Directory(path) if path == directory.path()),
            "{error:?}"
        );
        assert_eq!(error.to_string(), "is a directory");
    }
}

#[test]
fn a_limit_above_i64_max_terminates_and_is_bounded_by_the_rows() {
    let (_directory, index) = build();
    let seeds = [Seed {
        document_id: 1,
        jev_score: 1.0,
        content: "the anchor document with words".to_owned(),
    }];
    let terms = index
        .expansion_terms("anchor", &seeds, 20)
        .expect("expansion terms");
    assert!(!terms.is_empty(), "the seeds must produce candidates");

    // The old binding turned this into a negative SQL LIMIT (unbounded) and the
    // interleave walked ranks up to `usize::MAX`; returning at all is the
    // termination assertion, and the result is the real row set.
    let (hits, queries) = index
        .retrieve_expansion("\"anchor\"", &terms, &BTreeSet::new(), usize::MAX)
        .expect("a saturated limit is a bounded request");
    assert_eq!(hits.len(), 2, "both documents match the seed terms");
    assert!(queries.iter().all(|query| query.retrieved_count <= 2));

    let empty = BTreeSet::new();
    let all = index
        .retrieve("\"anchor\" OR \"document\"", &empty, usize::MAX, None)
        .expect("a saturated limit is a bounded request");
    assert_eq!(all.len(), 2, "the saturated LIMIT returns every match");
}
