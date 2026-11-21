//! Retrieval metrics and the TSV inputs the benchmark consumes.
//!
//! Everything in this module is deterministic: recall, MRR and percentiles are
//! computed from integer ranks and a handful of samples, never from wall
//! clock, so they are the part of this harness a test may assert (plan
//! invariant 3).
//!
//! # Metric definitions
//!
//! * `R@k` is `|ranked[..min(k, len)] ∩ relevant| / |relevant|`, where the
//!   intersection counts each document once.  A query whose qrels name no
//!   document has no denominator; `recall_at` returns `0.0` for it instead of
//!   inventing a perfect score.
//! * `MRR@k` is `1 / r` for the first relevant document at 1-based rank `r`
//!   within `k`, and `0.0` when no relevant document is in the prefix.
//! * [`percentile`] uses the nearest-rank definition: the `ceil(q * n)`-th
//!   smallest sample, clamped into `1..=n`; an empty sample is `0.0`.
//!
//! # Inputs
//!
//! `--queries`: `qid<TAB>query`.
//! `--qrels`: `qid<TAB>query<TAB>docid[,docid…][<TAB>lang]`, or, with
//! `--match title`, `qid<TAB>query<TAB>title[|title…][<TAB>lang]`.
//!
//! `#` comment lines and blank lines are skipped, a trailing tab is accepted
//! (it contributes an empty column), and a duplicate `qid` is an error that
//! names its line.

use std::collections::BTreeSet;

/// How a qrels row identifies its relevant documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Match {
    /// Build-order `document_id`, stripped of the `Hit.id` chunk identity.
    DocId,
    /// The exact `Hit.title`, with `|` separating several titles.
    Title,
}

impl Match {
    /// The value used in `--help` and the TSV metadata.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Match::DocId => "docid",
            Match::Title => "title",
        }
    }
}

/// One query row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryRow {
    /// Query id, unique across the file.
    pub(crate) qid: String,
    /// The query text handed to `search`.
    pub(crate) query: String,
}

/// The relevant documents of one qrels row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Relevant {
    /// `--match docid`
    DocIds(BTreeSet<i64>),
    /// `--match title`
    Titles(BTreeSet<String>),
}

/// One qrels row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QrelRow {
    /// Query id, unique across the file.
    pub(crate) qid: String,
    /// The query text handed to `search`.
    pub(crate) query: String,
    /// Relevant documents, keyed by the mode the file was parsed with.
    pub(crate) relevant: Relevant,
    /// Language label; rows without one are grouped under `-`.
    pub(crate) lang: String,
}

/// `|ranked[..min(k, len)] ∩ relevant| / |relevant|`.
///
/// The intersection is a set, so a repeated document id in `ranked` is counted
/// once and the result cannot exceed `1.0`.  An empty `relevant` set has no
/// denominator and returns `0.0`; `k == 0` returns `0.0`.
pub(crate) fn recall_at(ranked: &[i64], relevant: &BTreeSet<i64>, k: usize) -> f64 {
    if relevant.is_empty() || k == 0 {
        return 0.0;
    }
    let mut found = BTreeSet::new();
    for id in ranked.iter().take(k) {
        if relevant.contains(id) {
            found.insert(*id);
        }
    }
    found.len() as f64 / relevant.len() as f64
}

/// `1 / r` for the first relevant document within `k`, else `0.0`.
///
/// `k == 0` and an empty `relevant` set both return `0.0`.
pub(crate) fn mrr_at(ranked: &[i64], relevant: &BTreeSet<i64>, k: usize) -> f64 {
    if relevant.is_empty() {
        return 0.0;
    }
    for (position, id) in ranked.iter().take(k).enumerate() {
        if relevant.contains(id) {
            return 1.0 / (position + 1) as f64;
        }
    }
    0.0
}

/// The nearest-rank percentile of an ascending slice.
///
/// `sorted` must be ascending (callers sort once).  The returned sample is the
/// `ceil(q * n)`-th smallest, with the rank clamped into `1..=n`; `q <= 0.0`
/// therefore returns the minimum and `q >= 1.0` the maximum.  An empty slice,
/// or a NaN `q`, returns `0.0`; `query` always has at least one sample per
/// query (`--repeat >= 1`), so that branch is defensive only.
pub(crate) fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() || q.is_nan() {
        return 0.0;
    }
    if q <= 0.0 {
        return sorted[0];
    }
    if q >= 1.0 {
        return sorted[sorted.len() - 1];
    }
    let rank = (q * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Drop every element equal to its immediate predecessor.
///
/// `recall` runs this over document keys before scoring: several chunks of one
/// document can occupy adjacent ranks, and repeats would otherwise shift the
/// rank at which the first relevant document appears.
pub(crate) fn collapse_consecutive<T: PartialEq>(items: Vec<T>) -> Vec<T> {
    let mut collapsed: Vec<T> = Vec::with_capacity(items.len());
    for item in items {
        if collapsed.last() != Some(&item) {
            collapsed.push(item);
        }
    }
    collapsed
}

/// The columns of a line, with trailing empty columns dropped.
///
/// A trailing tab leaves one empty column and is accepted; an interior empty
/// column is a malformed row.
fn columns(line: &str) -> Vec<&str> {
    let mut columns: Vec<&str> = line.split('\t').collect();
    while columns.last() == Some(&"") {
        columns.pop();
    }
    columns
}

/// A line is data when it is neither blank nor a `#` comment.
fn is_data(line: &str) -> bool {
    let text = line.trim();
    !text.is_empty() && !text.starts_with('#')
}

/// Parse a `qid<TAB>query` file.
///
/// `allow_empty_query` exists for `dump`, the differential harness's
/// observation surface: the empty query is a boundary shape it must compare,
/// and the reference driver is handed it directly.  A benchmark run keeps the
/// stricter contract (an empty query has no metric to measure).  A row with
/// only a qid is still an error unless it carries the tab, so a malformed line
/// cannot be mistaken for an empty query.
pub(crate) fn parse_queries(text: &str, allow_empty_query: bool) -> Result<Vec<QueryRow>, String> {
    let mut rows = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (offset, line) in text.lines().enumerate() {
        let number = offset + 1;
        if !is_data(line) {
            continue;
        }
        let columns = columns(line);
        let (qid, query) = match columns.as_slice() {
            [qid] if line.contains('\t') => (*qid, ""),
            [qid, query] => (*qid, *query),
            _ => {
                return Err(format!(
                    "line {number}: a query row is `qid<TAB>query` (found {} column(s))",
                    columns.len()
                ))
            }
        };
        let qid = qid.trim();
        let query = query.trim();
        if qid.is_empty() {
            return Err(format!("line {number}: the query id is empty"));
        }
        if query.is_empty() && !allow_empty_query {
            return Err(format!("line {number}: the query text is empty"));
        }
        if !seen.insert(qid.to_owned()) {
            return Err(format!("line {number}: duplicate query id {qid:?}"));
        }
        rows.push(QueryRow {
            qid: qid.to_owned(),
            query: query.to_owned(),
        });
    }
    if rows.is_empty() {
        return Err("the queries file holds no query rows".to_owned());
    }
    Ok(rows)
}

/// Parse a qrels file with the given relevance keying.
pub(crate) fn parse_qrels(text: &str, mode: Match) -> Result<Vec<QrelRow>, String> {
    let mut rows = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (offset, line) in text.lines().enumerate() {
        let number = offset + 1;
        if !is_data(line) {
            continue;
        }
        let columns = columns(line);
        if !(3..=4).contains(&columns.len()) {
            return Err(format!(
                "line {number}: a qrels row is `qid<TAB>query<TAB>relevant[<TAB>lang]` (found {} column(s))",
                columns.len()
            ));
        }
        let qid = columns[0].trim();
        let query = columns[1].trim();
        if qid.is_empty() {
            return Err(format!("line {number}: the query id is empty"));
        }
        if query.is_empty() {
            return Err(format!("line {number}: the query text is empty"));
        }
        if !seen.insert(qid.to_owned()) {
            return Err(format!("line {number}: duplicate query id {qid:?}"));
        }
        let relevant = match mode {
            Match::DocId => Relevant::DocIds(parse_doc_ids(columns[2], number)?),
            Match::Title => Relevant::Titles(parse_titles(columns[2], number)?),
        };
        let lang = columns.get(3).map_or("-", |lang| lang.trim());
        let lang = if lang.is_empty() { "-" } else { lang };
        rows.push(QrelRow {
            qid: qid.to_owned(),
            query: query.to_owned(),
            relevant,
            lang: lang.to_owned(),
        });
    }
    if rows.is_empty() {
        return Err("the qrels file holds no qrels rows".to_owned());
    }
    Ok(rows)
}

fn parse_doc_ids(column: &str, number: usize) -> Result<BTreeSet<i64>, String> {
    let mut ids = BTreeSet::new();
    for part in column.split(',') {
        let text = part.trim();
        if text.is_empty() {
            continue;
        }
        let id: i64 = text
            .parse()
            .map_err(|_| format!("line {number}: docid {text:?} is not a non-negative integer"))?;
        if id < 0 {
            return Err(format!(
                "line {number}: docid {text:?} is not a non-negative integer"
            ));
        }
        ids.insert(id);
    }
    if ids.is_empty() {
        return Err(format!(
            "line {number}: the relevant column names no document id"
        ));
    }
    Ok(ids)
}

fn parse_titles(column: &str, number: usize) -> Result<BTreeSet<String>, String> {
    let mut titles = BTreeSet::new();
    for part in column.split('|') {
        let title = part.trim();
        if title.is_empty() {
            continue;
        }
        titles.insert(title.to_owned());
    }
    if titles.is_empty() {
        return Err(format!("line {number}: the relevant column names no title"));
    }
    Ok(titles)
}

#[cfg(test)]
mod tests {
    use super::{
        collapse_consecutive, mrr_at, parse_qrels, parse_queries, percentile, recall_at, Match,
        Relevant,
    };
    use std::collections::BTreeSet;

    fn set(ids: &[i64]) -> BTreeSet<i64> {
        ids.iter().copied().collect()
    }

    #[test]
    fn recall_at_counts_set_intersection_below_k() {
        let relevant = set(&[2, 4]);
        assert_eq!(recall_at(&[1, 2, 3], &relevant, 1), 0.0);
        assert_eq!(recall_at(&[1, 2, 3], &relevant, 2), 0.5);
        assert_eq!(recall_at(&[1, 2, 3], &relevant, 3), 0.5);
    }

    #[test]
    fn recall_at_handles_k_beyond_the_ranked_list() {
        let relevant = set(&[1, 2]);
        assert_eq!(recall_at(&[1], &relevant, 10), 0.5);
        assert_eq!(recall_at(&[1, 2], &relevant, 100), 1.0);
    }

    #[test]
    fn recall_at_with_empty_relevant_or_zero_k_is_zero() {
        assert_eq!(recall_at(&[1, 2], &BTreeSet::new(), 5), 0.0);
        assert_eq!(recall_at(&[1, 2], &set(&[1]), 0), 0.0);
    }

    #[test]
    fn recall_at_does_not_double_count_a_repeated_document() {
        let relevant = set(&[1, 2]);
        assert_eq!(recall_at(&[1, 1, 2], &relevant, 3), 1.0);
        assert_eq!(recall_at(&[1, 1], &relevant, 2), 0.5);
    }

    #[test]
    fn mrr_at_uses_the_first_hit_and_stops_at_k() {
        let relevant = set(&[1, 2]);
        assert_eq!(mrr_at(&[9, 1, 2], &relevant, 3), 0.5);
        assert_eq!(mrr_at(&[9, 1, 2], &relevant, 1), 0.0);
        assert_eq!(mrr_at(&[1], &relevant, 10), 1.0);
        assert_eq!(mrr_at(&[9], &relevant, 10), 0.0);
        assert_eq!(mrr_at(&[1], &BTreeSet::new(), 10), 0.0);
        assert_eq!(mrr_at(&[1], &relevant, 0), 0.0);
    }

    #[test]
    fn percentile_nearest_rank_on_one_and_two_elements() {
        assert_eq!(percentile(&[7.0], 0.5), 7.0);
        assert_eq!(percentile(&[10.0, 20.0], 0.5), 10.0);
        assert_eq!(percentile(&[10.0, 20.0], 0.6), 20.0);
        assert_eq!(percentile(&[10.0, 20.0], 0.95), 20.0);
    }

    #[test]
    fn percentile_nearest_rank_on_four_and_one_hundred_elements() {
        let four = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&four, 0.25), 1.0);
        assert_eq!(percentile(&four, 0.5), 2.0);
        assert_eq!(percentile(&four, 0.95), 4.0);
        let hundred: Vec<f64> = (1..=100).map(f64::from).collect();
        assert_eq!(percentile(&hundred, 0.5), 50.0);
        assert_eq!(percentile(&hundred, 0.95), 95.0);
        assert_eq!(percentile(&hundred, 0.99), 99.0);
    }

    #[test]
    fn percentile_outside_the_unit_interval_and_empty_slices() {
        let values = [1.0, 2.0, 3.0];
        assert_eq!(percentile(&values, 0.0), 1.0);
        assert_eq!(percentile(&values, -0.5), 1.0);
        assert_eq!(percentile(&values, 1.0), 3.0);
        assert_eq!(percentile(&values, 1.5), 3.0);
        assert_eq!(percentile(&[], 0.5), 0.0);
        assert_eq!(percentile(&values, f64::NAN), 0.0);
    }

    #[test]
    fn collapse_drops_only_consecutive_repeats() {
        assert_eq!(collapse_consecutive(vec![1, 1, 2, 2, 2, 1]), vec![1, 2, 1]);
        assert_eq!(collapse_consecutive(vec![1, 2, 3]), vec![1, 2, 3]);
        assert!(collapse_consecutive(Vec::<i64>::new()).is_empty());
    }

    #[test]
    fn queries_skip_comments_and_accept_a_trailing_tab() {
        let rows =
            parse_queries("# query set\n\nq1\tharbour light\t\nq2\tsnow\n", false).expect("rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].qid, "q1");
        assert_eq!(rows[0].query, "harbour light");
        assert_eq!(rows[1].query, "snow");
    }

    #[test]
    fn empty_query_text_is_accepted_only_when_asked_for() {
        let rows = parse_queries("q1\t\nq2\tRust\n", true).expect("rows");
        assert_eq!(rows[0].query, "");
        assert_eq!(rows[1].query, "Rust");
        let error = parse_queries("q1\n", true).expect_err("a bare qid is malformed");
        assert!(error.contains("found 1 column"), "{error}");
        let error = parse_queries("q1\t\n", false).expect_err("benchmark rows need text");
        assert!(error.contains("query text is empty"), "{error}");
    }

    #[test]
    fn duplicate_query_ids_name_the_line() {
        let error = parse_queries("q1\ta\n# comment\nq1\tb\n", false).expect_err("duplicate");
        assert!(error.contains("line 3"), "{error}");
        assert!(error.contains("duplicate query id"), "{error}");
    }

    #[test]
    fn qrels_parse_docids_and_lang() {
        let rows = parse_qrels(
            "# hand-chosen\nq1\tquery one\t3,1\tde\nq2\tquery two\t7\t\n",
            Match::DocId,
        )
        .expect("rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].lang, "de");
        assert_eq!(rows[1].lang, "-");
        assert_eq!(rows[0].relevant, Relevant::DocIds(set(&[1, 3])));
        assert_eq!(rows[1].relevant, Relevant::DocIds(set(&[7])));
    }

    #[test]
    fn qrels_reject_a_negative_docid() {
        let error = parse_qrels("q1\tq\t-1\n", Match::DocId).expect_err("negative docid");
        assert!(error.contains("line 1"), "{error}");
        assert!(error.contains("non-negative"), "{error}");
    }

    #[test]
    fn qrels_reject_an_empty_relevant_column() {
        let error = parse_qrels("q1\tq\t\n", Match::DocId).expect_err("empty");
        assert!(error.contains("line 1"), "{error}");
        assert!(error.contains("column(s)"), "{error}");
    }

    #[test]
    fn qrels_title_mode_splits_on_pipes_not_commas() {
        let rows = parse_qrels("q1\tq\tsmith, jones|north, south\n", Match::Title).expect("titles");
        assert_eq!(
            rows[0].relevant,
            Relevant::Titles(
                ["north, south".to_owned(), "smith, jones".to_owned()]
                    .into_iter()
                    .collect()
            )
        );
    }

    #[test]
    fn qrels_reject_duplicate_ids() {
        let error = parse_qrels("q1\tq\t1\nq1\tq\t2\n", Match::DocId).expect_err("duplicate");
        assert!(error.contains("line 2"), "{error}");
    }
}
