//! B9: per-file ranking with stable pagination (`W/core/src/store.rs:2645`).
//!
//! One row per document, its best chunk's raw `sag_bm25` score, ordered by
//! `(score, id)` and paged with a clamped 1-based page.  The bodies come from
//! the same materialiser as `retrieve`, so a contentless page keeps the
//! `SourceChanged` refusal instead of dropping a stale row.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use sag2_index::{
    open_recorded, CorpusIndex, Document, DocumentIdx, Hit, IndexOptions, QueryError, QueryOptions,
    RebuildPolicy,
};

/// One built fixture: the index file and the source tree it was built against.
struct Fixture {
    _directory: tempfile::TempDir,
    index: PathBuf,
    tree: PathBuf,
}

/// Build a contentless index over `files` (`name`, `contents`).
fn fixture(files: &[(&str, &str)], chunk_chars: usize) -> Fixture {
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
            // A contentless build reads the text from `path`; this is unused.
            text: "",
            path: Some(name),
            idx: DocumentIdx::Absent,
        })
        .collect();
    CorpusIndex::open(
        &index,
        &documents,
        "files-page-fixture",
        IndexOptions {
            chunk_chars,
            source_dir: Some(tree.clone()),
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the contentless fixture");
    Fixture {
        _directory: directory,
        index,
        tree,
    }
}

/// Open `index` for reading over its source tree.
fn open(fixture: &Fixture) -> CorpusIndex {
    open_recorded(
        &fixture.index,
        None,
        QueryOptions {
            source_dir: Some(fixture.tree.clone()),
            ..QueryOptions::default()
        },
    )
    .expect("open the fixture index")
}

/// One document's best chunk in a full chunk ranking: the first hit it
/// contributes, because `retrieve` returns `(score, id)` ascending.
fn best_per_document(hits: &[Hit]) -> Vec<&Hit> {
    let mut seen = BTreeSet::new();
    hits.iter()
        .filter(|hit| seen.insert(hit.document_id))
        .collect()
}

#[test]
fn a_page_lists_one_row_per_document_with_the_best_chunk() {
    let big = "Marker paragraph.\n\n".repeat(30);
    let fixture = fixture(
        &[
            ("big.md", &big),
            ("small-a.md", "Marker alpha."),
            ("small-b.md", "Marker beta."),
        ],
        60,
    );
    let index = open(&fixture);
    let expression = index.match_query("marker").expect("expression");
    let excluded = BTreeSet::new();

    // The fixture must exercise the per-document reduction: the big document
    // contributes several chunks, and the chunk ranking holds more rows than
    // the page's document count.
    let all = index
        .retrieve(&expression, &excluded, 1000, None)
        .expect("chunk ranking");
    let best = best_per_document(&all);
    assert_eq!(best.len(), 3, "three documents match");
    assert!(
        all.len() > best.len(),
        "the fixture must chunk the big document more than once"
    );

    let (hits, pagination) = index
        .search_files_page(&expression, &excluded, 1, 10, None)
        .expect("the page");
    assert_eq!(
        pagination,
        sag2_index::SearchPagination {
            total: 3,
            page: 1,
            page_size: 10,
        }
    );
    assert_eq!(hits.len(), 3, "one row per matching document");
    assert_eq!(
        hits.iter()
            .map(|hit| hit.document_id)
            .collect::<BTreeSet<_>>()
            .len(),
        3,
        "no document repeats across the page"
    );
    // The page is the chunk ranking reduced to its first row per document:
    // same ids, same raw scores, same order.
    assert_eq!(
        hits.iter()
            .map(|hit| (hit.id, hit.score))
            .collect::<Vec<_>>(),
        best.iter()
            .map(|hit| (hit.id, hit.score))
            .collect::<Vec<_>>()
    );
    for (page_hit, best_hit) in hits.iter().zip(&best) {
        assert_eq!(page_hit.content, best_hit.content);
        assert!(!page_hit.content.is_empty(), "the body is materialised");
    }
}

#[test]
fn equal_scores_keep_ascending_id_order() {
    // Equal token counts and one query term each: the two documents' BM25
    // scores are equal, so only the id tie-break decides the order.
    let fixture = fixture(
        &[
            ("alpha.md", "Marker qqq www eee rrr ttt yyy uuu iii ooo ppp"),
            ("beta.md", "Marker aaa sss ddd fff ggg hhh jjj kkk lll zzz"),
        ],
        2200,
    );
    let index = open(&fixture);
    let expression = index.match_query("marker").expect("expression");
    let (hits, pagination) = index
        .search_files_page(&expression, &BTreeSet::new(), 1, 10, None)
        .expect("the page");
    assert_eq!(pagination.total, 2);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].score, hits[1].score, "the fixture tie must hold");
    assert_eq!(
        hits.iter().map(|hit| hit.document_id).collect::<Vec<_>>(),
        vec![1, 2],
        "equal scores order by ascending chunk id"
    );
}

#[test]
fn page_boundaries_are_clamped() {
    let texts: Vec<(String, String)> = (1..=5)
        .map(|number| {
            (
                format!("doc-{number}.md"),
                format!("Marker unique{number}."),
            )
        })
        .collect();
    let files: Vec<(&str, &str)> = texts
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let fixture = fixture(&files, 2200);
    let index = open(&fixture);
    let expression = index.match_query("marker").expect("expression");
    let excluded = BTreeSet::new();

    let unpaged = index
        .search_files_page(&expression, &excluded, 1, 10, None)
        .expect("one page holds every document");
    assert_eq!(unpaged.1.total, 5);
    assert_eq!(unpaged.0.len(), 5);

    let first = index
        .search_files_page(&expression, &excluded, 1, 2, None)
        .expect("first page");
    assert_eq!((first.1.page, first.0.len()), (1, 2));
    let last = index
        .search_files_page(&expression, &excluded, 3, 2, None)
        .expect("last page");
    assert_eq!((last.1.page, last.0.len()), (3, 1));

    // Past the end and below the start both land on the effective page.
    let past = index
        .search_files_page(&expression, &excluded, 99, 2, None)
        .expect("a page past the end clamps");
    assert_eq!((past.1.page, past.0.len()), (3, 1));
    assert_eq!(
        past.0.iter().map(|hit| hit.id).collect::<Vec<_>>(),
        last.0.iter().map(|hit| hit.id).collect::<Vec<_>>()
    );
    let below = index
        .search_files_page(&expression, &excluded, 0, 2, None)
        .expect("page zero clamps to the first page");
    assert_eq!((below.1.page, below.0.len()), (1, 2));

    // Walking the pages reproduces the unpaged order exactly.
    let mut walked = Vec::new();
    for page in 1..=3 {
        walked.extend(
            index
                .search_files_page(&expression, &excluded, page, 2, None)
                .expect("page")
                .0
                .into_iter()
                .map(|hit| hit.id),
        );
    }
    assert_eq!(
        walked,
        unpaged.0.iter().map(|hit| hit.id).collect::<Vec<_>>()
    );
}

#[test]
fn an_empty_expression_has_no_page() {
    let fixture = fixture(&[("alpha.md", "Marker alpha.")], 2200);
    let index = open(&fixture);
    let (hits, pagination) = index
        .search_files_page("", &BTreeSet::new(), 5, 0, None)
        .expect("an empty expression is not an error");
    assert!(hits.is_empty());
    assert_eq!(
        pagination,
        sag2_index::SearchPagination {
            total: 0,
            page: 1,
            page_size: 1,
        }
    );
}

#[test]
fn a_changed_source_fails_the_page_instead_of_dropping_the_row() {
    let fixture = fixture(&[("alpha.md", "Marker alpha.")], 2200);
    fs::write(fixture.tree.join("alpha.md"), "Marker alpha changed.").expect("mutate");
    let index = open(&fixture);
    let expression = index.match_query("marker").expect("expression");
    let error = index
        .search_files_page(&expression, &BTreeSet::new(), 1, 10, None)
        .expect_err("a changed source must be refused, not dropped");
    match error {
        QueryError::SourceChanged { path } => {
            assert!(path.ends_with("alpha.md"), "got {}", path.display());
        }
        other => panic!("expected SourceChanged, got {other}"),
    }
}

#[test]
fn a_deleted_source_fails_the_page() {
    let fixture = fixture(&[("alpha.md", "Marker alpha.")], 2200);
    fs::remove_file(fixture.tree.join("alpha.md")).expect("delete");
    let index = open(&fixture);
    let expression = index.match_query("marker").expect("expression");
    let error = index
        .search_files_page(&expression, &BTreeSet::new(), 1, 10, None)
        .expect_err("a deleted source must be refused");
    assert!(matches!(
        error,
        QueryError::SourceIo { ref path, .. } if path.ends_with("alpha.md")
    ));
}
