//! `B21` (`S7-5`): the `read` and `grep` file tools.
//!
//! Every test builds its own contentless index from a temp source tree, so the
//! tools are exercised against the same `source_files` map and the same
//! sha256-verified read path the query materialiser uses.

use std::fs;
use std::path::{Path, PathBuf};

use sag2::{
    grep, list, open_recorded, read, CorpusIndex, Document, DocumentIdx, GrepRequest, IndexOptions,
    ListRequest, QueryError, QueryOptions, RebuildPolicy, ToolError, GREP_CHARACTER_LIMIT,
    READ_MAX_LENGTH,
};
use sha2::{Digest, Sha256};

/// Non-ASCII on purpose: every offset is a code point, not a byte and not a
/// UTF-16 unit.
const ALPHA: &str = "Alpha beta gamma.\n第二行有汉字和😀表情。\nthird line\n";

/// A second file, so ordering and scope are observable.
const BETA: &str = "Beta is here.\nBETA appears on another line.\ntrailing\n";

/// A file on disk that the index never receives.
const UNINDEXED: &str = "needle in an unindexed file\n";

struct Fixture {
    _directory: tempfile::TempDir,
    tree: PathBuf,
    index: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        fixture_with(ALPHA, BETA)
    }

    fn open(&self) -> CorpusIndex {
        open_recorded(
            &self.index,
            None,
            QueryOptions {
                source_dir: Some(self.tree.clone()),
                ..QueryOptions::default()
            },
        )
        .expect("reopen the contentless index")
    }
}

/// Build a fixture whose two indexed files hold `alpha`/`beta`.
fn fixture_with(alpha: &str, beta: &str) -> Fixture {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(tree.join("notes")).expect("source tree");
    fs::create_dir_all(tree.join("extra")).expect("extra tree");
    fs::write(tree.join("alpha.md"), alpha).expect("alpha");
    fs::write(tree.join("notes/beta.md"), beta).expect("beta");
    fs::write(tree.join("extra/unindexed.md"), UNINDEXED).expect("unindexed");
    let index = directory.path().join("index.sqlite");
    build(&tree, &index, &["alpha.md", "notes/beta.md"]);
    Fixture {
        _directory: directory,
        tree,
        index,
    }
}

fn build(tree: &Path, index: &Path, paths: &[&str]) -> CorpusIndex {
    let documents: Vec<Document> = paths
        .iter()
        .map(|path| Document {
            title: path,
            text: "",
            path: Some(*path),
            idx: DocumentIdx::Absent,
        })
        .collect();
    CorpusIndex::open(
        index,
        &documents,
        "tools-fixture",
        IndexOptions {
            source_dir: Some(tree.to_path_buf()),
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the fixture index")
    .0
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn tools_read_pages_in_code_points_and_clamps_past_the_end() {
    let fixture = Fixture::new();
    let index = fixture.open();
    let characters: Vec<char> = ALPHA.chars().collect();

    let first = read(&index, "alpha.md", 0, 9).expect("the first page reads");
    assert_eq!(first.content, characters[..9].iter().collect::<String>());
    assert_eq!(first.total_characters, characters.len());
    assert_eq!(first.version, sha256_hex(ALPHA.as_bytes()));
    assert!(first.has_more);
    assert_eq!(first.next_offset, Some(9));

    // The next page starts exactly where the tool said it would.
    let second =
        read(&index, "alpha.md", first.next_offset.unwrap(), 9).expect("the second page reads");
    assert_eq!(second.content, characters[9..18].iter().collect::<String>());
    assert_eq!(second.next_offset, Some(18));

    // A page longer than the cap is capped, not refused.
    let capped = read(&index, "alpha.md", 0, READ_MAX_LENGTH + 100).expect("the cap applies");
    assert_eq!(capped.content, ALPHA);

    // An offset past the end clamps to an empty final page.
    let past = read(&index, "alpha.md", characters.len() + 500, 10).expect("the offset clamps");
    assert_eq!(past.content, "");
    assert!(!past.has_more);
    assert_eq!(past.next_offset, None);
    assert_eq!(past.total_characters, characters.len());

    // Zero length is a caller mistake, not an empty page.
    match read(&index, "alpha.md", 0, 0) {
        Err(ToolError::InvalidRequest {
            field: "length", ..
        }) => {}
        other => panic!("expected a length refusal, got {other:?}"),
    }
}

#[test]
fn tools_read_requires_exactly_one_indexed_file() {
    let fixture = Fixture::new();
    let index = fixture.open();

    match read(&index, "extra/unindexed.md", 0, 10) {
        Err(ToolError::UnindexedPath { path }) => assert_eq!(path, "extra/unindexed.md"),
        other => panic!("expected an unindexed-path refusal, got {other:?}"),
    }
    match read(&index, ".", 0, 10) {
        Err(ToolError::AmbiguousPath { documents, .. }) => assert_eq!(documents, 2),
        other => panic!("expected an ambiguous-path refusal, got {other:?}"),
    }
    // A directory prefix that names one document still resolves.
    let nested = read(&index, "notes", 0, 4).expect("one document is a file");
    assert_eq!(nested.content, "Beta");
}

#[test]
fn tools_grep_matches_literally_and_case_insensitively() {
    let fixture = Fixture::new();
    let index = fixture.open();

    let all = grep(&index, &GrepRequest::new("beta")).expect("grep runs");
    assert_eq!(
        all.matches.len(),
        3,
        "alpha 'beta' + beta file 'Beta'/'BETA'"
    );
    assert_eq!(all.matches[0].path, "alpha.md");

    let exact = GrepRequest {
        case_sensitive: true,
        ..GrepRequest::new("beta")
    };
    let exact = grep(&index, &exact).expect("grep runs");
    assert_eq!(exact.matches.len(), 1, "lowercase 'beta' only");
    assert_eq!(exact.matches[0].path, "alpha.md");

    // The literal match offsets are code points.
    let cjk = grep(&index, &GrepRequest::new("汉字和😀")).expect("grep runs");
    assert_eq!(cjk.matches.len(), 1);
    let characters: Vec<char> = ALPHA.chars().collect();
    assert_eq!(
        &characters[cjk.matches[0].offset..cjk.matches[0].offset + cjk.matches[0].length]
            .iter()
            .collect::<String>(),
        "汉字和😀"
    );
    assert_eq!(cjk.matches[0].line, 2);
}

#[test]
fn tools_grep_supports_word_and_whole_line_matching() {
    let text = "cat concatenate cat.\ncat\n";
    let fixture = fixture_with(text, BETA);
    let rebuilt = fixture.open();
    let literal = grep(&rebuilt, &GrepRequest::new("cat")).expect("grep runs");
    assert_eq!(literal.matches.len(), 4, "'cat' inside concatenate counts");

    let word = GrepRequest {
        word: true,
        ..GrepRequest::new("cat")
    };
    let word = grep(&rebuilt, &word).expect("grep runs");
    assert_eq!(
        word.matches.len(),
        3,
        "the middle of 'concatenate' is excluded"
    );

    let line = GrepRequest {
        whole_line: true,
        ..GrepRequest::new("cat")
    };
    let line = grep(&rebuilt, &line).expect("grep runs");
    assert_eq!(line.matches.len(), 1);
    assert_eq!(line.matches[0].line, 2);
    assert_eq!(line.matches[0].offset, text.find("\ncat\n").unwrap() + 1);
}

#[test]
fn tools_grep_returns_context_and_stable_order() {
    let fixture = Fixture::new();
    let index = fixture.open();

    let found = grep(&index, &GrepRequest::new("appears")).expect("grep runs");
    assert_eq!(found.matches.len(), 1);
    let hit = &found.matches[0];
    assert_eq!(hit.path, "notes/beta.md");
    assert_eq!(hit.line, 2);
    assert_eq!(
        &hit.content,
        "Beta is here.\nBETA appears on another line.\ntrailing\n"
    );
    assert_eq!(hit.context_offset, 0);
    assert!(!hit.truncated);

    // Two files, file order then position order; the alpha hit comes first.
    let ordered = grep(&index, &GrepRequest::new("A")).expect("grep runs");
    let paths: Vec<&str> = ordered
        .matches
        .iter()
        .map(|hit| hit.path.as_str())
        .collect();
    let mut sorted = paths.clone();
    sorted.sort_unstable();
    assert_eq!(paths, sorted, "stored path order");
    for window in ordered.matches.windows(2) {
        if window[0].path == window[1].path {
            assert!(window[0].offset < window[1].offset, "position order");
        }
    }

    // Pagination skips matches in the same order.
    let page = GrepRequest {
        offset: 1,
        length: 1,
        ..GrepRequest::new("beta")
    };
    let page = grep(&index, &page).expect("grep runs");
    assert_eq!(page.offset, 1);
    assert_eq!(page.matches.len(), 1);
    assert_eq!(page.next_offset, Some(2));
    assert!(page.has_more);
}

#[test]
fn tools_grep_truncates_on_the_character_budget() {
    let line = "x".repeat(400);
    let text = (0..20)
        .map(|_| format!("needle {line}\n"))
        .collect::<String>();
    let fixture = fixture_with(&text, BETA);
    let index = fixture.open();

    let request = GrepRequest {
        length: 100,
        context_lines: 0,
        ..GrepRequest::new("needle")
    };
    let found = grep(&index, &request).expect("grep runs");
    assert!(
        found.matches.len() < 100,
        "the budget stops before the count does"
    );
    assert!(found.has_more);
    assert!(found.truncated);
    assert_eq!(found.character_limit, GREP_CHARACTER_LIMIT);
    assert!(found.returned_characters <= GREP_CHARACTER_LIMIT);
    assert_eq!(
        found.returned_characters,
        found
            .matches
            .iter()
            .map(|m| m.content.chars().count())
            .sum::<usize>()
    );
    assert_eq!(found.next_offset, Some(0 + found.matches.len()));
}

#[test]
fn tools_grep_only_sees_indexed_files() {
    let fixture = Fixture::new();
    let index = fixture.open();

    // The unindexed file contains "needle"; a corpus-wide grep must not see it.
    let corpus = grep(&index, &GrepRequest::new("needle")).expect("grep runs");
    assert!(corpus.matches.is_empty());

    match grep(
        &index,
        &GrepRequest {
            path: Some("extra/unindexed.md"),
            ..GrepRequest::new("needle")
        },
    ) {
        Err(ToolError::UnindexedPath { path }) => assert_eq!(path, "extra/unindexed.md"),
        other => panic!("expected an unindexed-path refusal, got {other:?}"),
    }

    // A glob filter applies to the indexed set only.
    let filtered = GrepRequest {
        pattern: Some("*.md"),
        ..GrepRequest::new("beta")
    };
    let filtered = grep(&index, &filtered).expect("grep runs");
    assert!(filtered.matches.iter().all(|hit| !hit.path.contains('/')));
}

#[test]
fn tools_list_orders_depth_first_and_pages() {
    let directory = tempfile::tempdir().expect("temp dir");
    let tree = directory.path().join("sources");
    fs::create_dir_all(tree.join("a")).expect("tree");
    fs::create_dir_all(tree.join("notes")).expect("tree");
    fs::write(tree.join("a/b.md"), "b\n").expect("file");
    fs::write(tree.join("a.txt"), "a\n").expect("file");
    fs::write(tree.join("notes/c.md"), "c\n").expect("file");
    let index_path = directory.path().join("index.sqlite");
    build(&tree, &index_path, &["a/b.md", "a.txt", "notes/c.md"]);
    let index = open_recorded(
        &index_path,
        None,
        QueryOptions {
            source_dir: Some(tree.clone()),
            ..QueryOptions::default()
        },
    )
    .expect("reopen");

    let listed = list(&index, &ListRequest::new()).expect("list runs");
    let paths: Vec<&str> = listed.items.iter().map(|item| item.path.as_str()).collect();
    assert_eq!(listed.order, "path_depth_first");
    assert_eq!(
        paths,
        vec!["a/b.md", "a.txt", "notes/c.md"],
        "a directory's child precedes the sibling leaf 'a.txt'"
    );

    let recursive = list(
        &index,
        &ListRequest {
            recursive: false,
            ..ListRequest::new()
        },
    )
    .expect("list runs");
    let paths: Vec<&str> = recursive
        .items
        .iter()
        .map(|item| item.path.as_str())
        .collect();
    assert_eq!(paths, vec!["a.txt"]);

    let pattern = list(
        &index,
        &ListRequest {
            pattern: Some("**/*.md"),
            ..ListRequest::new()
        },
    )
    .expect("list runs");
    let paths: Vec<&str> = pattern
        .items
        .iter()
        .map(|item| item.path.as_str())
        .collect();
    assert_eq!(paths, vec!["a/b.md", "notes/c.md"]);

    let scoped = list(
        &index,
        &ListRequest {
            path: Some("a"),
            ..ListRequest::new()
        },
    )
    .expect("list runs");
    assert_eq!(scoped.items.len(), 1);
    assert_eq!(scoped.items[0].path, "a/b.md");

    let page = list(
        &index,
        &ListRequest {
            offset: 1,
            length: 1,
            ..ListRequest::new()
        },
    )
    .expect("list runs");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].path, "a.txt");
    assert_eq!(page.next_offset, Some(2));
    assert!(page.has_more);

    match list(
        &index,
        &ListRequest {
            path: Some("missing"),
            ..ListRequest::new()
        },
    ) {
        Err(ToolError::UnindexedPath { path }) => assert_eq!(path, "missing"),
        other => panic!("expected an unindexed-path refusal, got {other:?}"),
    }
}

#[test]
fn tools_grep_surfaces_a_changed_source() {
    let fixture = Fixture::new();
    let index = fixture.open();
    fs::write(fixture.tree.join("alpha.md"), "changed underneath\n").expect("edit");

    match grep(&index, &GrepRequest::new("beta")) {
        Err(ToolError::Index(QueryError::SourceChanged { path })) => {
            assert!(path.ends_with("alpha.md"), "{}", path.display());
        }
        other => panic!("expected SourceChanged, got {other:?}"),
    }
    match read(&index, "alpha.md", 0, 1) {
        Err(ToolError::Index(QueryError::SourceChanged { path })) => {
            assert!(path.ends_with("alpha.md"), "{}", path.display());
        }
        other => panic!("expected SourceChanged, got {other:?}"),
    }
}
