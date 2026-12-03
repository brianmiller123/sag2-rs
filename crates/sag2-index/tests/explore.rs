//! The opt-in relationship graph (`S7-10`): profiles, edges and the side-car.
//!
//! The fixture is a contentless index, so every profile is built from the
//! sha256-verified source files and the side-car is the only writable artifact.
//! A separate CLI test covers the materialised path.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sag2_index::explore::{self, ExploreError, EDGE_LIMIT, EVIDENCE_TERM_LIMIT};
use sag2_index::{
    open_recorded, CorpusIndex, Document, DocumentIdx, IndexOptions, Language, Profile, QueryError,
    QueryOptions, RebuildPolicy,
};

/// One built fixture: the index file and the source tree it was built against.
struct Fixture {
    _directory: tempfile::TempDir,
    index: PathBuf,
    tree: PathBuf,
}

/// Build a contentless index over `files` (`name`, `contents`).
fn fixture(files: &[(&str, &str)]) -> Fixture {
    fixture_with_profile(files, Profile::Sag2ZhV1)
}

/// Build a contentless index with `profile`.
fn fixture_with_profile(files: &[(&str, &str)], profile: Profile) -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    for (name, contents) in files {
        let path = tree.join(name);
        fs::create_dir_all(path.parent().expect("a parent")).expect("source dir");
        fs::write(&path, contents).expect("source file");
    }
    let index = directory.path().join("index.sqlite");
    let documents: Vec<Document<'_>> = files
        .iter()
        .map(|(name, _)| Document {
            title: name,
            // A contentless build reads the text from `path`.
            text: "",
            path: Some(name),
            idx: DocumentIdx::Absent,
        })
        .collect();
    CorpusIndex::open(
        &index,
        &documents,
        "explore-fixture",
        IndexOptions {
            source_dir: Some(tree.clone()),
            profile,
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the fixture");
    Fixture {
        _directory: directory,
        index,
        tree,
    }
}

/// Open the fixture for reading with its source tree.
fn open(fixture: &Fixture) -> CorpusIndex {
    open_recorded(
        &fixture.index,
        None,
        QueryOptions {
            source_dir: Some(fixture.tree.clone()),
            ..QueryOptions::default()
        },
    )
    .expect("open the fixture")
}

/// The side-car file the graph writes beside the index.
fn side_car(index: &Path) -> PathBuf {
    let mut name = index.file_name().expect("a file name").to_os_string();
    name.push(".explore.json");
    index.with_file_name(name)
}

/// The index's certified schema and metadata, as a comparison snapshot.
type IndexFacts = (Vec<(String, String)>, Vec<(String, String)>);

/// Read the index's certified schema and metadata.
fn index_facts(index: &Path) -> IndexFacts {
    let db = Connection::open(index).expect("open the fixture");
    let schema = db
        .prepare("SELECT type, name FROM sqlite_master ORDER BY type, name")
        .expect("schema statement")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("schema rows")
        .collect::<Result<_, _>>()
        .expect("schema values");
    let metadata = db
        .prepare("SELECT key, value FROM rust_index_metadata ORDER BY key")
        .expect("metadata statement")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("metadata rows")
        .collect::<Result<_, _>>()
        .expect("metadata values");
    (schema, metadata)
}

/// The related document ids of `document_id`.
fn related_ids(index: &CorpusIndex, document_id: i64, limit: usize) -> Vec<i64> {
    explore::related_documents(index, document_id, limit)
        .expect("the graph answers")
        .into_iter()
        .map(|document| document.document_id)
        .collect()
}

#[test]
fn related_documents_link_the_related_document_and_filter_boilerplate() {
    let fixture = fixture(&[
        (
            "alpha.md",
            "# Raft consensus\n\nCopyright 2026 Example Corp. All rights reserved.\n\nThe raft \
             consensus protocol elects a leader through log replication. A follower accepts the \
             leader's append entries.",
        ),
        (
            "beta.md",
            "# Consensus notes\n\nRaft leader election replicates the log to every follower. The \
             consensus protocol tolerates a failed leader.",
        ),
        (
            "gamma.md",
            "# Garden notes\n\nCopyright 2026 Example Corp. All rights reserved.\n\nTomato \
             seedlings ripen in the greenhouse while the irrigation timer waters the beds.",
        ),
    ]);
    let index = open(&fixture);
    let related = explore::related_documents(&index, 1, 5).expect("graph for alpha");
    let ids: Vec<i64> = related
        .iter()
        .map(|document| document.document_id)
        .collect();
    assert!(ids.contains(&2), "alpha must relate to beta, got {ids:?}");
    assert!(
        !ids.contains(&3),
        "the shared copyright footer must not relate alpha to gamma, got {ids:?}"
    );
    let beta = related
        .iter()
        .find(|document| document.document_id == 2)
        .expect("beta is related");
    assert!(!beta.evidence.is_empty(), "an edge carries evidence terms");
    assert!(
        beta.evidence.iter().all(|term| term.chars().count() >= 2),
        "short terms are filtered: {:?}",
        beta.evidence
    );
    assert!(
        !beta.evidence.iter().any(|term| term.contains("copyright")),
        "boilerplate must not be evidence: {:?}",
        beta.evidence
    );
}

#[test]
fn shared_import_statements_do_not_create_a_relationship() {
    let fixture = fixture(&[
        (
            "delta.py",
            "import os\nimport sys\nfrom pathlib import Path\n\n\"\"\"Greenhouse tomatoes ripen \
             under glass.\"\"\"\n",
        ),
        (
            "epsilon.py",
            "import os\nimport sys\nfrom pathlib import Path\n\n\"\"\"Lighthouse beams sweep the \
             harbour.\"\"\"\n",
        ),
    ]);
    let index = open(&fixture);
    let related = explore::related_documents(&index, 1, 5).expect("graph for delta");
    assert!(
        related.is_empty(),
        "only import lines are shared, so there is no relationship: {related:?}"
    );
}

#[test]
fn each_document_keeps_at_most_five_edges_and_two_when_asked() {
    let fixture = fixture(&[
        (
            "one.md",
            "The orchard apple harvest ripens across the valley in one crate.",
        ),
        (
            "two.md",
            "The orchard apple harvest ripens across the valley in two crates.",
        ),
        (
            "three.md",
            "The orchard apple harvest ripens across the valley in three crates.",
        ),
        (
            "four.md",
            "The orchard apple harvest ripens across the valley in four crates.",
        ),
        (
            "five.md",
            "The orchard apple harvest ripens across the valley in five crates.",
        ),
        (
            "six.md",
            "The orchard apple harvest ripens across the valley in six crates.",
        ),
        (
            "seven.md",
            "The orchard apple harvest ripens across the valley in seven crates.",
        ),
    ]);
    let index = open(&fixture);
    let all = explore::related_documents(&index, 1, 10).expect("graph for one");
    assert_eq!(all.len(), EDGE_LIMIT, "one keeps five of six candidates");
    assert!(
        all.windows(2).all(|pair| pair[0].score >= pair[1].score),
        "edges are ordered by score: {all:?}"
    );
    assert_eq!(related_ids(&index, 1, 2).len(), 2);
    assert!(related_ids(&index, 1, 0).is_empty());
}

#[test]
fn evidence_is_capped_at_sixteen_terms() {
    let body = "able baker charlie delta echo foxtrot golf hotel india juliet kilo lima mike \
                november oscar papa quebec romeo sierra tango uniform victor whiskey xray yankee \
                zulu";
    let fixture = fixture(&[("phonetic-one.md", body), ("phonetic-two.md", body)]);
    let index = open(&fixture);
    let related = explore::related_documents(&index, 1, 5).expect("graph");
    assert_eq!(
        related.len(),
        1,
        "the identical bodies relate the two documents"
    );
    assert_eq!(
        related[0].evidence.len(),
        EVIDENCE_TERM_LIMIT,
        "more than sixteen shared terms are truncated: {:?}",
        related[0].evidence
    );
}

#[test]
fn the_side_car_is_a_separate_file_and_the_index_is_unchanged() {
    let fixture = fixture(&[
        (
            "alpha.md",
            "# Raft consensus\n\nThe raft consensus protocol elects a leader through log \
             replication.",
        ),
        (
            "beta.md",
            "# Consensus notes\n\nRaft leader election replicates the log to every follower.",
        ),
    ]);
    let before = index_facts(&fixture.index);
    let index = open(&fixture);
    let first = explore::related_documents(&index, 1, 5).expect("graph");
    let after = index_facts(&fixture.index);
    assert_eq!(
        before, after,
        "the graph must not write the certified index"
    );
    assert!(
        !before.0.iter().any(|(_, name)| name.contains("explore")),
        "no explore table reached sqlite_master: {:?}",
        before.0
    );

    let path = side_car(&fixture.index);
    assert!(path.exists(), "the cache lives beside the index");
    let cache: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).expect("the side-car reads")).expect("valid JSON");
    assert_eq!(cache["version"], explore::EXPLORE_VERSION);
    assert_eq!(
        cache["documents"]
            .as_object()
            .expect("a documents object")
            .len(),
        2,
        "both profiles are cached"
    );

    let second = explore::related_documents(&index, 1, 5).expect("cached graph");
    assert_eq!(first, second, "a cache hit returns the same edges");
}

#[test]
fn a_changed_source_is_refused() {
    let fixture = fixture(&[
        (
            "alpha.md",
            "# Raft consensus\n\nThe raft consensus protocol elects a leader through log \
             replication.",
        ),
        (
            "beta.md",
            "# Consensus notes\n\nRaft leader election replicates the log to every follower.",
        ),
    ]);
    fs::write(
        fixture.tree.join("alpha.md"),
        "The source moved after the build.",
    )
    .expect("mutate the source");
    let index = open(&fixture);
    let error = explore::related_documents(&index, 1, 5).expect_err("a changed source is refused");
    assert!(
        matches!(error, ExploreError::Query(QueryError::SourceChanged { .. })),
        "expected SourceChanged, got {error:?}"
    );
}

#[test]
fn a_multilingual_profile_supplies_the_terms() {
    let fixture = fixture_with_profile(
        &[
            (
                "un.md",
                "# Protocole\n\nLe protocole de consensus élit un chef et réplique le journal \
                 vers chaque serveur.",
            ),
            (
                "deux.md",
                "# Consensus\n\nLe chef réplique le journal du protocole de consensus vers chaque \
                 serveur.",
            ),
            (
                "trois.md",
                "# Jardin\n\nLes tomates mûrissent dans la serre pendant l'été.",
            ),
        ],
        Profile::Multilingual {
            language: Language::Fr,
        },
    );
    let index = open(&fixture);
    assert_eq!(
        index.profile(),
        Profile::Multilingual {
            language: Language::Fr
        }
    );
    let related = explore::related_documents(&index, 1, 5).expect("graph for un");
    let ids: Vec<i64> = related
        .iter()
        .map(|document| document.document_id)
        .collect();
    assert!(ids.contains(&2), "the French documents relate, got {ids:?}");
    assert!(
        !ids.contains(&3),
        "the garden text is unrelated, got {ids:?}"
    );
}
