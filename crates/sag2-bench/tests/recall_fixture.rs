//! End-to-end recall assertion on the self-made three-language fixture.
//!
//! The expected numbers are computed by hand from the fixture design, not read
//! back from a previous run.  `crates/sag2-bench/fixtures/qrels.tsv` documents
//! the 1-based document-id mapping (sorted paths: de 1..12, en 13..24,
//! ru 25..36, then the non-relevant ru distractors 37..40) and why each query
//! retrieves exactly the set its qrels names.
//!
//! Recall is run with `--max-hops 0`: the expansion stage draws terms from
//! every seed word, so at `--max-hops 1+` any shared function word pulls in
//! documents outside the hand-chosen set.  Hop 0 isolates the metric arithmetic
//! (and DPP still reorders the head, so the assertion must not depend on it).
//!
//! # Hand computation
//!
//! Latin-script languages (de, en) have four queries: group A (3 relevant
//! documents, all retrieved), group B (1, retrieved), group C (4, all
//! retrieved), and `none` (1 relevant document, absent query word, nothing
//! retrieved).  DPP only *permutes* the first ten candidates, and every
//! candidate of a retrieved group is relevant, so `R@k = min(k, m) / m` holds
//! for every k regardless of the permutation:
//!
//! ```text
//! A (m=3): R@1=1/3  R@2=2/3  R@3=3/3  R@5=1  R@10=1   MRR=1
//! B (m=1): R@1=1    R@2=1    R@3=1    R@5=1  R@10=1   MRR=1
//! C (m=4): R@1=1/4  R@2=2/4  R@3=3/4  R@5=1  R@10=1   MRR=1
//! none   : R@k=0 for every k (nothing is retrieved)    MRR=0
//!
//! mean R@1  = (1/3 + 1 + 1/4 + 0) / 4 = (4/12 + 12/12 + 3/12) / 4 = 19/48
//! mean R@2  = (2/3 + 1 + 2/4 + 0) / 4 = (4/6  +  6/6  + 3/6)  / 4 = 13/24
//! mean R@3  = (3/3 + 1 + 3/4 + 0) / 4 = (4/4  +  4/4  + 3/4)  / 4 = 11/16
//! mean R@5  = (1   + 1 + 1   + 0) / 4 =                            3/4
//! mean R@10 = (1   + 1 + 1   + 0) / 4 =                            3/4
//! MRR@10    = (1   + 1 + 1   + 0) / 4 =                            3/4
//! ```
//!
//! Russian: the tokenizer dual-emits a word run *and* its code points for
//! scripts the reference classifier cannot split, so every Cyrillic query
//! carries single-letter terms that every Russian document contains.  Each of
//! the four ru queries therefore retrieves every Russian document, and the
//! qrels names the twelve real documents (25..36) as relevant.  The four
//! one-word distractor notes (37..40, ru-13..16) are not relevant and match at
//! most a couple of single-letter terms, so they rank below all twelve qrels
//! documents.  That makes the metric order-sensitive: the twelve relevant
//! documents occupy the first twelve ranks in any internal order, so
//!
//! ```text
//! good order: R@1  = 1/12   (4 queries * the value / 4)
//!             R@2  = 2/12   R@3 = 3/12   R@5 = 5/12   R@10 = 10/12
//!             MRR@10 = 1
//! bad order:  a distractor at rank 1 gives R@1 = 0, and one inside the top
//!             ten gives R@10 <= 9/12 - the assertions below pin good order.
//! ```
//!
//! Total over the 12 queries (de and en sums, then ru):
//!
//! ```text
//! R@1  = (4*19/48 + 4*19/48 + 4*1/12)  / 12 = (19/12+19/12+4/12)/12 = 7/24
//! R@2  = (4*13/24 + 4*13/24 + 4*2/12)  / 12 = 5/12
//! R@3  = (4*11/16 + 4*11/16 + 4*3/12)  / 12 = 13/24
//! R@5  = (4*3/4   + 4*3/4   + 4*5/12)  / 12 = 23/36
//! R@10 = (4*3/4   + 4*3/4   + 4*10/12) / 12 = 7/9
//! MRR  = (4*3/4   + 4*3/4   + 4*1)     / 12 = 5/6
//! ```
//!
//! `fused` and `baseline` have the same membership at hop 0, hence the same
//! values: the fused list is the DPP-reordered head of the same set.  They can
//! only diverge once expansion adds candidates, which this hop-0 arithmetic
//! deliberately excludes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The `recall` binary under test.
const BENCH: &str = env!("CARGO_BIN_EXE_sag2-bench");

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn run(arguments: &[&str]) -> String {
    let output = Command::new(BENCH)
        .args(arguments)
        .output()
        .unwrap_or_else(|error| panic!("cannot run {BENCH} {arguments:?}: {error}"));
    assert!(
        output.status.success(),
        "{BENCH} {arguments:?} failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("the report is UTF-8")
}

/// Build the fixture index once into `CARGO_TARGET_TMPDIR` and return the file.
fn fixture_index(label: &str) -> (PathBuf, PathBuf) {
    let fixtures = manifest_dir().join("fixtures");
    let output = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("recall-fixture-{label}"));
    if output.exists() {
        fs::remove_dir_all(&output).expect("clear the previous fixture output");
    }
    let corpus = fixtures.join("corpus");
    let output_text = output.to_string_lossy().to_string();
    run(&[
        "build",
        "--input",
        &corpus.to_string_lossy(),
        "--output",
        &output_text,
        "--repeat",
        "1",
        "--keep",
        "--format",
        "tsv",
    ]);
    (output.join("index").join("index.sqlite"), fixtures)
}

/// The columns of the body row for `scope`/`ranked`, in report order.
fn row<'a>(report: &'a str, scope: &str, ranked: &str) -> Vec<&'a str> {
    for line in report.lines() {
        if line.starts_with('#') {
            continue;
        }
        let columns: Vec<&str> = line.split('\t').collect();
        if columns.len() >= 3 && columns[0] == scope && columns[1] == ranked {
            return columns;
        }
    }
    panic!("no {scope}/{ranked} row in:\n{report}");
}

fn cell(value: f64) -> String {
    format!("{value:.6}")
}

fn assert_row(report: &str, scope: &str, ranked: &str, n: usize, expected: &[f64]) {
    let columns = row(report, scope, ranked);
    assert_eq!(
        columns.len(),
        3 + expected.len(),
        "{scope}/{ranked}: {columns:?}"
    );
    assert_eq!(columns[2], n.to_string(), "{scope}/{ranked}: {columns:?}");
    for (position, value) in expected.iter().enumerate() {
        assert_eq!(
            columns[3 + position],
            cell(*value),
            "{scope}/{ranked} column {} of {columns:?}",
            position
        );
    }
}

#[test]
fn fixture_recall_matches_the_hand_computed_values() {
    let (index, fixtures) = fixture_index("metrics");
    let qrels = fixtures.join("qrels.tsv");
    let report = run(&[
        "recall",
        "--index",
        &index.to_string_lossy(),
        "--qrels",
        &qrels.to_string_lossy(),
        "--k",
        "1,2,3,5,10",
        "--max-hops",
        "0",
        "--format",
        "tsv",
    ]);

    let header = report
        .lines()
        .find(|line| line.starts_with("scope\t"))
        .expect("a header row");
    assert_eq!(header, "scope\tranked\tn\tR@1\tR@2\tR@3\tR@5\tR@10\tMRR@10");

    let latin = [
        19.0 / 48.0,
        13.0 / 24.0,
        11.0 / 16.0,
        3.0 / 4.0,
        3.0 / 4.0,
        3.0 / 4.0,
    ];
    for scope in ["de", "en"] {
        assert_row(&report, scope, "fused", 4, &latin);
        assert_row(&report, scope, "baseline", 4, &latin);
    }

    let russian = [
        1.0 / 12.0,
        2.0 / 12.0,
        3.0 / 12.0,
        5.0 / 12.0,
        10.0 / 12.0,
        1.0,
    ];
    assert_row(&report, "ru", "fused", 4, &russian);
    assert_row(&report, "ru", "baseline", 4, &russian);

    let total = [
        7.0 / 24.0,
        5.0 / 12.0,
        13.0 / 24.0,
        23.0 / 36.0,
        7.0 / 9.0,
        5.0 / 6.0,
    ];
    assert_row(&report, "total", "fused", 12, &total);
    assert_row(&report, "total", "baseline", 12, &total);
}

#[test]
fn absent_queries_score_zero_and_cutoffs_change_recall() {
    let (index, fixtures) = fixture_index("cutoffs");
    let qrels = fixtures.join("qrels.tsv");

    // A third k value must be honoured: k=3 gives R@3, which differs from both
    // R@2 and R@5, so a table hard-coded to 1,2,5,10 cannot produce it.
    let report = run(&[
        "recall",
        "--index",
        &index.to_string_lossy(),
        "--qrels",
        &qrels.to_string_lossy(),
        "--k",
        "3",
        "--max-hops",
        "0",
        "--format",
        "tsv",
    ]);
    assert_eq!(
        report
            .lines()
            .find(|line| line.starts_with("scope\t"))
            .expect("a header row"),
        "scope\tranked\tn\tR@3\tMRR@3"
    );
    // mean R@3 = 11/16 for a Latin language; MRR@3 = 3/4.
    let found = row(&report, "en", "fused");
    assert_eq!(found[3], cell(11.0 / 16.0), "{found:?}");
    assert_eq!(found[4], cell(3.0 / 4.0), "{found:?}");
    // Russian R@3 = 3/12: the cutoff is per-k, not a copied Latin value.
    let found = row(&report, "ru", "fused");
    assert_eq!(found[3], cell(3.0 / 12.0), "{found:?}");

    // A one-row qrels with an absent query proves the zero path directly.
    let single = Path::new(env!("CARGO_TARGET_TMPDIR")).join("recall-absent.tsv");
    fs::write(&single, "# absent word\nabsent\tzephyr\t21\ten\n").expect("write qrels");
    let report = run(&[
        "recall",
        "--index",
        &index.to_string_lossy(),
        "--qrels",
        &single.to_string_lossy(),
        "--k",
        "1,10",
        "--max-hops",
        "0",
        "--format",
        "tsv",
    ]);
    let found = row(&report, "en", "fused");
    assert_eq!(found[3], cell(0.0), "{found:?}");
    assert_eq!(found[4], cell(0.0), "{found:?}");
    assert_eq!(found[5], cell(0.0), "{found:?}");

    // `--match title` keys the same three retrieved documents by exact title.
    // en-01..en-03 are document ids 13..15 (the qrels mapping comment), and
    // their titles are unique, so R@1 = 1/3 and R@3 = 3/3 while MRR@3 = 1.
    let titles = Path::new(env!("CARGO_TARGET_TMPDIR")).join("recall-titles.tsv");
    fs::write(
        &titles,
        "title-case\tlighthouse glimmers\ten-01|en-02|en-03\ten\n",
    )
    .expect("write title qrels");
    let report = run(&[
        "recall",
        "--index",
        &index.to_string_lossy(),
        "--qrels",
        &titles.to_string_lossy(),
        "--k",
        "1,3",
        "--max-hops",
        "0",
        "--match",
        "title",
        "--format",
        "tsv",
    ]);
    assert!(report.contains("# match: title"), "{report}");
    let found = row(&report, "en", "fused");
    assert_eq!(found[3], cell(1.0 / 3.0), "{found:?}");
    assert_eq!(found[4], cell(1.0), "{found:?}");
    assert_eq!(found[5], cell(1.0), "{found:?}");
}
