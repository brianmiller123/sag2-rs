//! Canary: `sag_bm25` scores like SQLite's built-in `bm25`.
//!
//! The index's ranking SQL scores with the cached `sag_stats` blob, so a
//! narrowed MATCH still uses the unfiltered expression's IDF and average
//! length.  The built-in `bm25(chunk_fts,2,2,1)` is the independent reference:
//! over the *base* expression it computes the same statistics, and a required
//! term expressed as a `rowid` restriction narrows the rows without changing
//! them (the shape `SAG-Wiki`'s `native_ranking_matches_sqlite_*` test uses).
//! A weight or column-mapping drift on either side breaks the equality.
//!
//! The public `CorpusIndex::retrieve` path is compared with raw SQL on the same
//! `chunk_fts` rows; `register_rank` puts the extension on the raw connection
//! too, so this also pins that the linked archive is usable outside the pool.

use std::collections::BTreeSet;

use rusqlite::{params, Connection};
use sag2_index::{
    register_rank, CorpusIndex, Document, DocumentIdx, IndexOptions, Profile, RebuildPolicy,
};

const EXPRESSION: &str = "\"alpha\" OR \"beta\" OR \"zulu\"";
/// The ranking limit, above the pruning threshold so the full `BASE_SQL` shape
/// is the one under test (three phrases never trigger the pruning branch).
const LIMIT: usize = 100;

/// The ranking SQL with the built-in scorer; the same text `BASE_SQL` uses.
const BASE_SQL: &str = "WITH top_hits AS MATERIALIZED (\
    SELECT rowid,bm25(chunk_fts,2,2,1) AS score FROM chunk_fts \
    WHERE chunk_fts MATCH ? \
    AND rowid NOT IN (SELECT value FROM json_each(?)) \
    ORDER BY score,rowid LIMIT ?) \
    SELECT rowid,score FROM top_hits ORDER BY score,rowid";

/// [`BASE_SQL`] plus a required term as a rowid restriction on the base
/// expression, exactly the reference test's shape.
const REQUIRED_SQL: &str = "WITH top_hits AS MATERIALIZED (\
    SELECT rowid,bm25(chunk_fts,2,2,1) AS score FROM chunk_fts \
    WHERE chunk_fts MATCH ? \
    AND rowid NOT IN (SELECT value FROM json_each(?)) \
    AND +rowid IN (SELECT rowid FROM chunk_fts WHERE chunk_fts MATCH ?) \
    ORDER BY score,rowid LIMIT ?) \
    SELECT rowid,score FROM top_hits ORDER BY score,rowid";

fn corpus() -> (Vec<String>, Vec<String>) {
    let words = ["alpha", "beta", "gamma", "delta", "epsilon"];
    let mut titles = Vec::new();
    let mut texts = Vec::new();
    for position in 0..24 {
        titles.push(format!(
            "{} {}",
            words[position % words.len()],
            words[(position + 1) % words.len()]
        ));
        // `zulu` is the rare term: a required-term restriction on it must
        // shrink the candidate set, while the base expression still matches.
        let heading = if position % 4 == 0 {
            "zulu"
        } else {
            words[(position + 2) % words.len()]
        };
        let mut body = format!(
            "{} {} {} {} {} section{position}",
            words[position % words.len()],
            words[(position + 2) % words.len()],
            words[(position + 3) % words.len()],
            words[(position + 4) % words.len()],
            words[position % words.len()],
        );
        if position % 4 == 0 {
            body.push_str(" zulu");
        }
        texts.push(format!("# {heading} report\n\n{body}"));
    }
    (titles, texts)
}

fn pair(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, f64)> {
    Ok((row.get(0)?, row.get(1)?))
}

fn expected(
    db: &Connection,
    sql: &str,
    expression: &str,
    excluded_json: &str,
    required: Option<&str>,
) -> Vec<(i64, f64)> {
    let mut statement = db.prepare(sql).expect("prepare the reference SQL");
    let rows = match required {
        None => statement
            .query_map(params![expression, excluded_json, LIMIT as i64], pair)
            .expect("run the reference SQL"),
        Some(required) => statement
            .query_map(
                params![expression, excluded_json, required, LIMIT as i64],
                pair,
            )
            .expect("run the reference SQL"),
    };
    rows.collect::<rusqlite::Result<_>>().expect("rows")
}

fn pairs(index: &CorpusIndex, excluded: &BTreeSet<i64>, term: Option<&str>) -> Vec<(i64, f64)> {
    index
        .retrieve(EXPRESSION, excluded, LIMIT, term)
        .expect("retrieve")
        .into_iter()
        .map(|hit| (hit.id, hit.score))
        .collect()
}

#[test]
fn sag_bm25_matches_sqlite_bm25_with_and_without_a_required_term() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("index.sqlite");
    let (titles, texts) = corpus();
    let documents: Vec<Document> = titles
        .iter()
        .zip(&texts)
        .map(|(title, text)| Document {
            title,
            text,
            path: None,
            idx: DocumentIdx::Absent,
        })
        .collect();
    let (index, _) = CorpusIndex::open(
        &path,
        &documents,
        "fixture",
        IndexOptions {
            chunk_chars: 512,
            profile: Profile::Sag2ZhV1,
            rebuild: RebuildPolicy::Always,
            ..IndexOptions::default()
        },
    )
    .expect("build the fixture index");

    let excluded: BTreeSet<i64> = [1, 4].into_iter().collect();
    let excluded_json =
        serde_json::to_string(&excluded.iter().copied().collect::<Vec<_>>()).expect("excluded ids");
    let db = Connection::open(&path).expect("open the fixture");
    register_rank(&db).expect("register the extension on the reference connection");

    let base = pairs(&index, &excluded, None);
    assert!(!base.is_empty(), "the expression must match rows");
    assert_eq!(
        base,
        expected(&db, BASE_SQL, EXPRESSION, &excluded_json, None),
        "sag_bm25 and built-in bm25 must agree on the unfiltered ranking"
    );
    assert!(
        base.iter().all(|(id, _)| !excluded.contains(id)),
        "the excluded ids must stay out of the ranking"
    );

    let required = pairs(&index, &excluded, Some("zulu"));
    assert!(!required.is_empty(), "the required term must match rows");
    assert!(
        required.len() < base.len(),
        "the required-term restriction must narrow the candidate set ({} vs {})",
        required.len(),
        base.len()
    );
    assert_eq!(
        required,
        expected(
            &db,
            REQUIRED_SQL,
            EXPRESSION,
            &excluded_json,
            Some("\"zulu\"")
        ),
        "sag_bm25 and built-in bm25 must agree on the required-term ranking"
    );
}
