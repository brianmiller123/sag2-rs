//! B1: path/exclude scope resolution and its retrieval invariants (`S4-5`).
//!
//! A scope is resolved once from `source_files`, filters the candidate set
//! before `ORDER BY ... LIMIT`, and leaves the scores corpus-wide, so a scoped
//! ranking is exactly the unscoped ranking filtered by document.  Every hop of
//! an expansion keeps the scope.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use sag2_index::{
    open_recorded, CorpusIndex, Document, DocumentIdx, ExpansionTerm, Hit, IndexOptions,
    QueryError, QueryOptions, RebuildPolicy, Seed,
};

/// One built fixture: the index file and the source tree it was built against.
struct Fixture {
    _directory: tempfile::TempDir,
    index: PathBuf,
    tree: PathBuf,
}

/// The corpus every scope test starts from.  `b/three.md` shares `harbour` but
/// not `alpha`, so an expansion hop can leave `a/` when it is unscoped.
const FILES: [(&str, &str); 3] = [
    (
        "a/one.md",
        "Alpha harbour one delta echo foxtrot golf hotel.",
    ),
    (
        "a/nested/two.md",
        "Alpha harbour nested india juliet kilo lima.",
    ),
    ("b/three.md", "Harbour three mike november oscar papa."),
];

fn fixture(source_dir: bool) -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    for (name, contents) in FILES {
        let path = tree.join(name);
        fs::create_dir_all(path.parent().expect("a parent")).expect("source dir");
        fs::write(&path, contents).expect("source file");
    }
    let index = directory.path().join("index.sqlite");
    let documents: Vec<Document<'_>> = FILES
        .iter()
        .map(|(name, contents)| Document {
            title: name,
            // A contentless build reads the text from `path`; a materialised
            // build has no source tree to read, so it chunks this text.
            text: if source_dir { "" } else { contents },
            path: Some(name),
            idx: DocumentIdx::Absent,
        })
        .collect();
    CorpusIndex::open(
        &index,
        &documents,
        "scope-fixture",
        IndexOptions {
            source_dir: source_dir.then(|| tree.clone()),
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

fn open(fixture: &Fixture, source_dir: bool) -> CorpusIndex {
    open_recorded(
        &fixture.index,
        None,
        QueryOptions {
            source_dir: source_dir.then(|| fixture.tree.clone()),
            ..QueryOptions::default()
        },
    )
    .expect("open the fixture index")
}

/// A contentless fixture whose corpus rows name absolute paths, which is what
/// the JSONL loader stores verbatim.  The directory loader's relative spelling
/// is covered by [`fixture`].
fn verbatim_fixture() -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(&tree).expect("source tree");
    // The open path resolves the source root, so store the same canonical
    // absolute spelling the matcher derives.
    let tree = fs::canonicalize(&tree).expect("canonical source tree");
    let absolute: Vec<String> = FILES
        .iter()
        .map(|(name, contents)| {
            let path = tree.join(name);
            fs::create_dir_all(path.parent().expect("a parent")).expect("source dir");
            fs::write(&path, contents).expect("source file");
            path.to_string_lossy().into_owned()
        })
        .collect();
    let index = directory.path().join("index.sqlite");
    let documents: Vec<Document<'_>> = FILES
        .iter()
        .zip(&absolute)
        .map(|((name, _), path)| Document {
            title: name,
            text: "",
            path: Some(path.as_str()),
            idx: DocumentIdx::Absent,
        })
        .collect();
    CorpusIndex::open(
        &index,
        &documents,
        "scope-verbatim-fixture",
        IndexOptions {
            source_dir: Some(tree.clone()),
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the verbatim-path fixture");
    Fixture {
        _directory: directory,
        index,
        tree,
    }
}

fn resolve(index: &CorpusIndex, paths: &[&str], excludes: &[&str]) -> Option<Vec<i64>> {
    let paths: Vec<String> = paths.iter().map(|value| (*value).to_owned()).collect();
    let excludes: Vec<String> = excludes.iter().map(|value| (*value).to_owned()).collect();
    index
        .resolve_scope(&paths, &excludes)
        .expect("the scope resolves")
        .map(|ids| ids.to_vec())
}

fn ids(hits: &[Hit]) -> Vec<i64> {
    hits.iter().map(|hit| hit.id).collect()
}

#[test]
fn a_directory_scope_is_the_full_ranking_filtered_by_document() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    let expression = index.match_query("harbour").expect("expression");
    let excluded = BTreeSet::new();

    let full = index
        .retrieve(&expression, &excluded, 10, None)
        .expect("the unscoped ranking");
    assert_eq!(full.len(), 3, "all three documents match");

    let scope = resolve(&index, &["a"], &[]).expect("a scope");
    assert_eq!(scope, vec![1, 2]);

    let scoped = index
        .retrieve_scoped(&expression, &excluded, 10, None, Some(&scope))
        .expect("the scoped ranking");
    let expected: Vec<&Hit> = full
        .iter()
        .filter(|hit| scope.contains(&hit.document_id))
        .collect();
    assert_eq!(
        scoped.iter().map(|hit| hit.id).collect::<Vec<_>>(),
        expected.iter().map(|hit| hit.id).collect::<Vec<_>>()
    );
    for (scoped_hit, full_hit) in scoped.iter().zip(&expected) {
        assert_eq!(
            scoped_hit.score, full_hit.score,
            "statistics stay corpus-wide: a scoped hit keeps its unscoped score"
        );
        assert_eq!(scoped_hit.content, full_hit.content);
    }
}

#[test]
fn an_exact_file_scope_selects_only_that_file() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    let expression = index.match_query("harbour").expect("expression");
    let scope = resolve(&index, &["a/nested/two.md"], &[]).expect("a scope");
    assert_eq!(scope, vec![2]);
    let hits = index
        .retrieve_scoped(&expression, &BTreeSet::new(), 10, None, Some(&scope))
        .expect("the scoped ranking");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].document_id, 2);
}

#[test]
fn an_absolute_file_path_matches_a_verbatim_absolute_stored_path() {
    let fixture = verbatim_fixture();
    let index = open(&fixture, true);
    let absolute = fixture.tree.join("a/nested/two.md");
    let absolute = absolute.to_string_lossy().into_owned();

    let scope = resolve(&index, &[absolute.as_str()], &[]).expect("a scope");
    assert_eq!(
        scope,
        vec![2],
        "an absolute request must match the stored absolute path"
    );
}

#[test]
fn a_relative_file_path_matches_a_verbatim_absolute_stored_path() {
    let fixture = verbatim_fixture();
    let index = open(&fixture, true);

    let file = resolve(&index, &["a/nested/two.md"], &[]).expect("a scope");
    assert_eq!(
        file,
        vec![2],
        "a relative request must match through the source root"
    );

    let directory = resolve(&index, &["a"], &[]).expect("a directory scope");
    assert_eq!(directory, vec![1, 2], "a relative prefix still matches");
}

#[test]
fn an_exclude_glob_drops_the_matching_files() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    let expression = index.match_query("harbour").expect("expression");

    // `*` does not cross `/`, so this excludes `a/one.md` only.
    let shallow = resolve(&index, &["a"], &["a/*.md"]).expect("a scope");
    assert_eq!(shallow, vec![2]);
    let hits = index
        .retrieve_scoped(&expression, &BTreeSet::new(), 10, None, Some(&shallow))
        .expect("the scoped ranking");
    assert_eq!(ids(&hits).len(), 1);
    assert_eq!(hits[0].document_id, 2);

    // `**` crosses directories, so this excludes everything under `a/`.
    let deep = resolve(&index, &["a"], &["a/**"]).expect("a scope");
    assert_eq!(deep, Vec::<i64>::new(), "an empty scope, not an error");
    assert!(index
        .retrieve_scoped(&expression, &BTreeSet::new(), 10, None, Some(&deep))
        .expect("an empty scope returns no rows")
        .is_empty());
}

#[test]
fn an_unmatched_path_is_a_zero_hit_scope_not_an_error() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    let expression = index.match_query("harbour").expect("expression");
    let scope = resolve(&index, &["no-such-directory"], &[]).expect("a scope");
    assert_eq!(scope, Vec::<i64>::new());
    assert!(index
        .retrieve_scoped(&expression, &BTreeSet::new(), 10, None, Some(&scope))
        .expect("the query runs")
        .is_empty());
    let (hits, pagination) = index
        .search_files_page(&expression, &BTreeSet::new(), 1, 10, Some(&scope))
        .expect("the page runs");
    assert!(hits.is_empty());
    assert_eq!(pagination.total, 0);
}

#[test]
fn a_scoped_page_counts_and_pages_only_the_scope() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    let expression = index.match_query("harbour").expect("expression");
    let scope = resolve(&index, &["a"], &[]).expect("a scope");
    assert_eq!(scope, vec![1, 2]);

    let (first, pagination) = index
        .search_files_page(&expression, &BTreeSet::new(), 1, 1, Some(&scope))
        .expect("the first scoped page");
    assert_eq!(
        pagination,
        sag2_index::SearchPagination {
            total: 2,
            page: 1,
            page_size: 1,
        }
    );
    assert_eq!(first.len(), 1);
    assert!(scope.contains(&first[0].document_id));

    let (second, pagination) = index
        .search_files_page(&expression, &BTreeSet::new(), 2, 1, Some(&scope))
        .expect("the second scoped page");
    assert_eq!((pagination.page, second.len()), (2, 1));
    assert_ne!(second[0].document_id, first[0].document_id);
    assert!(scope.contains(&second[0].document_id));
}

#[test]
fn a_scope_covering_every_document_means_no_filter() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    assert_eq!(resolve(&index, &["a", "b"], &[]), None);
    assert_eq!(resolve(&index, &[], &[]), None);
    assert_eq!(
        resolve(&index, &[], &["no-such-glob/*"]),
        None,
        "an exclude that matches nothing leaves every document in"
    );
}

#[test]
fn scope_resolution_is_cached_per_canonical_request() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    let first = index
        .resolve_scope(&["a".to_owned()], &[])
        .expect("the scope resolves")
        .expect("a filtered scope");
    let second = index
        .resolve_scope(&["a/".to_owned()], &[])
        .expect("the canonical request hits the cache")
        .expect("a filtered scope");
    assert!(
        Arc::ptr_eq(&first, &second),
        "a canonical repeat returns the cached id list"
    );
    assert_eq!(first.as_ref(), &[1, 2]);
}

#[test]
fn a_materialised_index_refuses_a_scope() {
    let fixture = fixture(false);
    let index = open(&fixture, false);
    let error = index
        .resolve_scope(&["a".to_owned()], &[])
        .expect_err("a materialised index stores no path map");
    assert!(matches!(error, QueryError::ScopeUnsupported), "got {error}");
}

#[test]
fn an_invalid_exclude_glob_is_refused() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    let error = index
        .resolve_scope(&[], &["a/[/".to_owned()])
        .expect_err("an invalid glob pattern");
    match error {
        QueryError::ScopePattern { pattern, .. } => assert_eq!(pattern, "a/[/"),
        other => panic!("expected ScopePattern, got {other}"),
    }
}

/// A query with at least eight quoted phrases and `limit >= 100` runs the
/// hop-0 pruning statement.  The scoped call must execute that statement (its
/// scope predicate makes it a different SQL text) and still return exactly the
/// unscoped rows filtered by document.
#[test]
fn a_scoped_pruning_pass_matches_the_filtered_ranking() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    let expression = index
        .match_query("alpha harbour one delta echo foxtrot golf hotel")
        .expect("expression");
    assert!(
        expression.matches('"').count() >= 16,
        "the pruning branch needs at least eight quoted phrases: {expression}"
    );
    let excluded = BTreeSet::new();
    // The pruning preconditions depend only on the expression and the limit,
    // so an unscoped decision other than `NotAttempted` proves the scoped call
    // below executes the scoped pruning statement too.
    let decision = index
        .retrieve_with_decision(&expression, &excluded, 100)
        .expect("the pruning decision");
    assert_ne!(
        decision.pruning,
        sag2_index::PruningDecision::NotAttempted,
        "the fixture must enter the pruning branch"
    );
    let full = index
        .retrieve(&expression, &excluded, 100, None)
        .expect("the unscoped pruning pass");
    let scope = resolve(&index, &["a"], &[]).expect("a scope");
    let scoped = index
        .retrieve_scoped(&expression, &excluded, 100, None, Some(&scope))
        .expect("the scoped pruning pass");
    let expected: Vec<&Hit> = full
        .iter()
        .filter(|hit| scope.contains(&hit.document_id))
        .collect();
    assert_eq!(
        scoped.iter().map(|hit| hit.id).collect::<Vec<_>>(),
        expected.iter().map(|hit| hit.id).collect::<Vec<_>>()
    );
    for (scoped_hit, full_hit) in scoped.iter().zip(&expected) {
        assert_eq!(scoped_hit.score, full_hit.score);
    }
}

/// The seeds of the hop-0 query's hits.
fn seeds(index: &CorpusIndex, expression: &str) -> Vec<Seed> {
    let hits = index
        .retrieve(expression, &BTreeSet::new(), 10, None)
        .expect("hop 0");
    assert_eq!(hits.len(), 2, "both `alpha` documents seed the expansion");
    hits.iter()
        .map(|hit| Seed {
            document_id: hit.document_id,
            jev_score: 0.0,
            content: hit.content.clone(),
        })
        .collect()
}

#[test]
fn an_expansion_hop_keeps_the_scope() {
    let fixture = fixture(true);
    let index = open(&fixture, true);
    let query = "alpha";
    let expression = index.match_query(query).expect("expression");
    let seeds = seeds(&index, &expression);
    let terms: Vec<ExpansionTerm> = index
        .expansion_terms(query, &seeds, 20)
        .expect("expansion terms");
    assert!(
        terms.iter().any(|term| term.term == "harbour"),
        "the fixture needs a term that leaves a/: {:?}",
        terms.iter().map(|term| &term.term).collect::<Vec<_>>()
    );

    let (unscoped, _) = index
        .retrieve_expansion(&expression, &terms, &BTreeSet::new(), 10)
        .expect("the unscoped hop");
    assert!(
        unscoped.iter().any(|hit| hit.document_id == 3),
        "unscoped expansion reaches b/three.md through harbour"
    );
    let scores: BTreeMap<i64, f64> = unscoped.iter().map(|hit| (hit.id, hit.score)).collect();

    let scope = resolve(&index, &["a"], &[]).expect("a scope");
    let (scoped, queries) = index
        .retrieve_expansion_scoped(&expression, &terms, &BTreeSet::new(), 10, Some(&scope))
        .expect("the scoped hop");
    assert!(!scoped.is_empty(), "the scoped hop still retrieves a/");
    for hit in &scoped {
        assert!(
            scope.contains(&hit.document_id),
            "hop selected document {} outside the scope",
            hit.document_id
        );
        assert_eq!(
            Some(&hit.score),
            scores.get(&hit.id),
            "a scoped hop keeps the unscoped score"
        );
    }
    for query in &queries {
        for selected in &query.selected {
            assert!(scope.contains(&selected.document_id));
        }
    }
}
