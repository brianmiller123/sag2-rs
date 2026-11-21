//! Gate A: `CorpusIndex.retrieve` (`sag2.py:454-549`).
//!
//! Every SQL string, the pruning boundary and the `chunks` materialisation are
//! copied from the reference implementation; design §13.4 makes the SQL text
//! itself part of the contract (`MATERIALIZED` and `+rowid` are load-bearing).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use rusqlite::{params, Connection};
use sag2_json::{compact_json, Value};

/// The ranking query (`sag2.py:484-490`), byte for byte.
pub const BASE_SQL: &str = concat!(
    "WITH top_hits AS MATERIALIZED (",
    "SELECT rowid,sag_bm25(chunk_fts,?,2,2,1) AS score FROM chunk_fts ",
    "WHERE chunk_fts MATCH ? ",
    "AND rowid NOT IN (SELECT value FROM json_each(?)) ",
    "ORDER BY score,rowid LIMIT ?) SELECT rowid,score FROM top_hits ORDER BY score,rowid"
);

/// The substitution `sag2.py:506-509` applies to [`BASE_SQL`] for pruning.
const PRUNE_NEEDLE: &str = "ORDER BY score,rowid LIMIT ?)";
const PRUNE_REPLACEMENT: &str = "AND +rowid IN (SELECT rowid FROM chunk_fts WHERE chunk_fts \
                                 MATCH ?) ORDER BY score,rowid LIMIT ?)";

/// The per-expression statistics blob (`sag2.py:487-492`).
pub const SAG_STATS_SQL: &str =
    "SELECT sag_stats(chunk_fts) FROM chunk_fts WHERE chunk_fts MATCH ? LIMIT 1";

const CHUNKS_SQL: &str = "SELECT id,document_id,title,heading,content,full_doc,spans,characters,\
                          source_id FROM chunks WHERE id IN (SELECT value FROM json_each(?))";

/// The projection `retrieve_expansion` needs to interleave on, without the row
/// body (`retrieve.rs` Q-1).
const CHUNK_DOCUMENTS_SQL: &str =
    "SELECT id,document_id FROM chunks WHERE id IN (SELECT value FROM json_each(?))";

/// A retrieved chunk with its BM25 score (`sag2.py:525-532`).
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// The `chunks.id` row id.
    pub id: i64,
    /// The document the chunk belongs to.
    pub document_id: i64,
    /// The document title.
    pub title: String,
    /// The chunk's heading (`""` when none).
    pub heading: String,
    /// The chunk text (materialised from `spans` in `source_dir` mode).
    pub content: String,
    /// The whole document, when the index stores it.
    pub full_doc: Option<String>,
    /// Code-point spans into the source text.
    pub spans: Vec<(u64, u64)>,
    /// Character count the chunk reports.
    pub characters: u32,
    /// The source identifier the index built.
    pub source_id: String,
    /// The `sag_bm25` score (negative; lower is better).
    pub score: f64,
}

/// The hop-0 pruning branch's outcome (`sag2.py:500-520`).
///
/// The branch is only reachable for an unrestricted retrieval (`term = None`)
/// with `limit >= 100`, at least eight quoted phrases and one IDF per phrase.
/// A per-term retrieval therefore always reports [`NotAttempted`], as does an
/// unrestricted one whose limit or expression shape fails a precondition.
///
/// [`NotAttempted`]: PruningDecision::NotAttempted
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruningDecision {
    /// A precondition of the branch did not hold, so it never ran.
    NotAttempted,
    /// The branch ran and its acceptance test failed; the full ranking was used.
    Rejected,
    /// The branch ran and was accepted; the returned rows are its restricted
    /// ranking.
    Accepted,
}

impl PruningDecision {
    /// The wire name (`sag2.py:500-520`): `not_attempted`, `rejected` or
    /// `accepted`.
    pub fn as_str(self) -> &'static str {
        match self {
            PruningDecision::NotAttempted => "not_attempted",
            PruningDecision::Rejected => "rejected",
            PruningDecision::Accepted => "accepted",
        }
    }
}

/// One retrieval and the hop-0 pruning branch's decision.
///
/// [`CorpusIndex::retrieve`](crate::CorpusIndex::retrieve) returns only the
/// hits; this carries the branch's decision as well, which is the quantity a
/// differential harness needs to tell "both pruned" from "both fell back".
#[derive(Debug, Clone, PartialEq)]
pub struct Retrieval {
    /// The retrieved rows, exactly as
    /// [`CorpusIndex::retrieve`](crate::CorpusIndex::retrieve) returns them.
    pub hits: Vec<Hit>,
    /// How the pruning branch decided for this retrieval.
    pub pruning: PruningDecision,
}

/// Everything one retrieval pass sends to the ranking query, built once.
///
/// `retrieve_expansion` ranks one expression per hop with up to twenty terms,
/// and every term shares the expression, the excluded set and the limit.  The
/// request builds the variable-length parts once; [`key`](Self::key) then
/// produces the cache key with reference-count bumps only.
pub(crate) struct RankRequest {
    /// The hop's `ranking` expression, quoted terms joined by `OR`.
    pub(crate) expression: Arc<str>,
    /// The hop's ascending, de-duplicated excluded ids.
    pub(crate) excluded: Arc<[i64]>,
    /// `compact_json` of `excluded`, the single `json_each(?)` parameter.
    pub(crate) excluded_json: String,
    /// The ranking `LIMIT`.
    pub(crate) limit: usize,
}

impl RankRequest {
    pub(crate) fn new(expression: &str, excluded: &BTreeSet<i64>, limit: usize) -> Self {
        let excluded: Arc<[i64]> = excluded.iter().copied().collect::<Vec<i64>>().into();
        let excluded_json = compact_json(&Value::Array(
            excluded.iter().copied().map(Value::Int).collect(),
        ));
        RankRequest {
            expression: Arc::from(expression),
            excluded,
            excluded_json,
            limit,
        }
    }

    /// The functional key of one ranking: everything `rank` reads from its
    /// arguments.  Reader identity is not part of it, because it cannot change
    /// the rows or their order.
    pub(crate) fn key(&self, term: Option<&str>) -> RankKey {
        RankKey {
            expression: Arc::clone(&self.expression),
            excluded: Arc::clone(&self.excluded),
            limit: self.limit,
            term: term.map(Arc::from),
        }
    }
}

/// `(expression, sorted excluded ids, limit, term)` (`sag2.py:499`).
///
/// The variable-length parts are `Arc`-shared, so a clone is reference-count
/// bumps, never a string or vector copy.  `Arc<str>`/`Arc<[i64]>` compare and
/// hash by content, so `term: None` and `term: Some("")` stay distinct.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct RankKey {
    expression: Arc<str>,
    excluded: Arc<[i64]>,
    limit: usize,
    term: Option<Arc<str>>,
}

/// A failure of the read path.
///
/// This enum is `#[non_exhaustive]`: a new variant is not a breaking change, so
/// downstream matches must carry a wildcard arm (`other => …`).
#[derive(Debug)]
#[non_exhaustive]
pub enum QueryError {
    /// SQLite rejected a statement or the file.
    Sqlite(crate::SqliteError),
    /// The `sag_stats` blob is not a sequence of `f64`s.
    InvalidRankStats,
    /// A `chunks` row does not decode into [`Hit`].
    MalformedRow {
        /// The column that failed to decode.
        column: &'static str,
    },
    /// A ranked id has no `chunks` row (Python would raise `KeyError`).
    MissingChunk(i64),
    /// The file behind this handle was rebuilt from another corpus.
    ///
    /// A reader observed a commit and the persisted signature, provenance or
    /// statistics no longer match what this index validated at open, so the
    /// rows a query would read and the statistics it would score them with
    /// describe different corpora.  Reopen the path instead of querying this
    /// handle.
    ///
    /// The refusal is latched on the handle: once any reader has observed a
    /// replacement, every later read through the pool's readers returns this
    /// variant (with the first observed field), whatever connection would have
    /// served it, until the path is reopened.  One shape reaches it through the
    /// pool instead: a handle whose pool is still cold — one a builder entry
    /// point returned, since a build never queries — fails while opening its
    /// readers, so its reads return
    /// [`QueryError::Pool`]`(`[`OpenError::IndexReplaced`](crate::OpenError::IndexReplaced)`)`.
    /// Handle memos loaded at open (the statistics, the frequency map, the
    /// alias pattern) are consulted only inside the guarded snapshot, so no
    /// memo can answer after the corpus moved.
    ///
    /// # `field`
    ///
    /// The persisted fact that differs, in these shapes:
    ///
    /// * a `metadata.signature` component: `fingerprint`, `chunk_chars`,
    ///   `index_schema`, `source_dir`, `chunk_policy`, `plain_text_default`;
    /// * `signature` itself when the stored value is not a signature array, has
    ///   another length, or the `metadata` row is gone;
    /// * `rust_index_metadata` when the provenance map differs or is absent,
    ///   or `rust_index_metadata.<key>` naming the first differing key
    ///   (`format_version`, `tokenizer_version`, `analysis`, `sqlite_version`,
    ///   `sag2_rs_version`, …);
    /// * `index_statistics` when the persisted statistics differ from the ones
    ///   this handle loaded.
    ///
    /// # What the check cannot see
    ///
    /// Detection rests on SQLite's pager epoch (`PRAGMA data_version`), which
    /// moves when the 16-byte database header region SQLite compares changes.
    /// A whole-file copy or rename that lands with an identical header region —
    /// the usual shape of a replacement made outside SQLite — therefore moves
    /// nothing: the pager keeps its cache and the handle keeps serving the rows
    /// it opened on.  The check also cannot tell a same-corpus rebuild by an
    /// upgraded binary apart from a corpus change: the provenance rows differ
    /// (`rust_index_metadata.<key>`), so it is refused exactly like a
    /// replacement even though its answers would be the same; reopening the path
    /// is the remedy in both cases.
    IndexReplaced {
        /// The persisted fact that changed; see the variant docs for the full
        /// vocabulary.
        field: String,
    },
    /// The file's identity could not be read while this handle was live.
    ///
    /// The pool retried once; the guard stays armed and its epoch is not
    /// advanced, so the next query compares the file again rather than serving
    /// it unverified.  Reopen the path if this persists; the raw SQLite cause
    /// is kept.
    IndexUnreadable {
        /// What SQLite reported while reading the identity.
        source: crate::SqliteError,
    },
    /// The lazy query pool could not open its readers.
    ///
    /// Only reachable through an index a builder entry point returned and a
    /// caller then queried: the read-only open entry points warm the pool
    /// before they return, so their failure is [`crate::OpenError`].
    Pool(crate::OpenError),
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryError::Sqlite(error) => write!(formatter, "{error}"),
            QueryError::InvalidRankStats => {
                write!(
                    formatter,
                    "sag_stats returned a blob that is not a sequence of f64"
                )
            }
            QueryError::MalformedRow { column } => {
                write!(formatter, "chunks.{column} does not decode")
            }
            QueryError::MissingChunk(id) => write!(formatter, "ranked chunk id {id} has no row"),
            QueryError::IndexReplaced { field } => write!(
                formatter,
                "the index was rebuilt while this handle was open: {field} changed; \
                 reopen the path"
            ),
            QueryError::IndexUnreadable { source } => write!(
                formatter,
                "the index file's identity could not be read ({source}); the handle \
                 stays guarded, retry or reopen the path"
            ),
            QueryError::Pool(error) => write!(formatter, "query pool: {error}"),
        }
    }
}

impl std::error::Error for QueryError {}

impl From<rusqlite::Error> for QueryError {
    fn from(error: rusqlite::Error) -> Self {
        QueryError::Sqlite(error.into())
    }
}

/// `re.findall(r'"((?:""|[^"])*)"', expression)` (`sag2.py:502`).
///
/// The captured text keeps doubled quotes as two characters, exactly like the
/// regex group, because the pruning subset rebuilds the phrases verbatim.
pub(crate) fn quoted_phrases(expression: &str) -> Vec<String> {
    let chars: Vec<char> = expression.chars().collect();
    let mut phrases = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '"' {
            index += 1;
            continue;
        }
        index += 1;
        let mut phrase = String::new();
        let mut closed = false;
        while index < chars.len() {
            if chars[index] == '"' {
                if chars.get(index + 1) == Some(&'"') {
                    phrase.push_str("\"\"");
                    index += 2;
                    continue;
                }
                index += 1;
                closed = true;
                break;
            }
            phrase.push(chars[index]);
            index += 1;
        }
        if !closed {
            break;
        }
        phrases.push(phrase);
    }
    phrases
}

/// `struct.unpack(f"{len(blob) // 8}d", blob)[1:]` (`sag2.py:504`).
pub(crate) fn decode_idfs(blob: &[u8]) -> Result<Vec<f64>, QueryError> {
    if !blob.len().is_multiple_of(8) {
        return Err(QueryError::InvalidRankStats);
    }
    let values: Vec<f64> = blob
        .chunks_exact(8)
        .map(|chunk| {
            let bytes: [u8; 8] = chunk.try_into().expect("chunks_exact yields 8 bytes");
            f64::from_le_bytes(bytes)
        })
        .collect();
    Ok(values.get(1..).unwrap_or(&[]).to_vec())
}

/// `sorted(range(len(idfs)), key=lambda i: -idfs[i])[: math.ceil(len * 0.55)]`
/// (`sag2.py:503-505`).  `sorted` is stable, so equal IDFs keep index order.
pub(crate) fn top_idf_indices(idfs: &[f64]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..idfs.len()).collect();
    order.sort_by(|&left, &right| {
        idfs[right]
            .partial_cmp(&idfs[left])
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    order.truncate((idfs.len() as f64 * 0.55).ceil() as usize);
    order
}

/// The SQLite `LIMIT` for a `usize` request.
///
/// SQLite takes a **signed** 64-bit integer and reads a negative one as "no
/// limit", so `usize as i64` above `i64::MAX` wraps to a negative value and
/// turns a bounded request into an unbounded one.  Saturating means "as many
/// rows as exist", which is what the caller asked for.
pub(crate) fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// Run one ranking query and collect `(rowid, score)` in result order.
pub(crate) fn run_query(
    db: &Connection,
    sql: &str,
    stats: &[u8],
    query: &str,
    excluded_json: &str,
    limit: usize,
    subset: Option<&str>,
) -> Result<Vec<(i64, f64)>, rusqlite::Error> {
    let limit = sql_limit(limit);
    let mut statement = db.prepare_cached(sql)?;
    let mut rows = match subset {
        Some(subset) => statement.query(params![stats, query, excluded_json, subset, limit])?,
        None => statement.query(params![stats, query, excluded_json, limit])?,
    };
    let mut ranked = Vec::new();
    while let Some(row) = rows.next()? {
        ranked.push((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?));
    }
    Ok(ranked)
}

/// The pruning variant of [`BASE_SQL`] with the unselected phrases excluded.
pub(crate) fn pruned_sql() -> String {
    BASE_SQL.replace(PRUNE_NEEDLE, PRUNE_REPLACEMENT)
}

/// One ranked row without the chunk body: `(id, document_id, score)`.
///
/// `retrieve_expansion` interleaves on these triples and materialises only the
/// rows it keeps, so the discarded rows never decode `content`, `full_doc` or
/// `spans`.  `score` is the per-term `sag_bm25` value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RankedRow {
    /// The chunk id (`chunk_fts.rowid`).
    pub(crate) id: i64,
    /// The document the chunk belongs to.
    pub(crate) document_id: i64,
    /// The per-term `sag_bm25` score.
    pub(crate) score: f64,
}

/// `sag2.py:525-532`: read the `chunks` rows for `ranked` and attach scores.
pub(crate) fn materialize(db: &Connection, ranked: &[(i64, f64)]) -> Result<Vec<Hit>, QueryError> {
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Value> = ranked.iter().map(|(id, _)| Value::Int(*id)).collect();
    let ids_json = compact_json(&Value::Array(ids));
    let mut statement = db.prepare_cached(CHUNKS_SQL)?;
    let mut rows = statement.query([ids_json])?;
    let mut by_id = HashMap::with_capacity(ranked.len());
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let spans: String = row.get(6)?;
        let characters: i64 = row.get(7)?;
        let hit = Hit {
            id,
            document_id: row.get(1)?,
            title: row.get(2)?,
            heading: row.get(3)?,
            content: row.get(4)?,
            full_doc: Some(row.get(5)?),
            spans: serde_json::from_str(&spans)
                .map_err(|_| QueryError::MalformedRow { column: "spans" })?,
            characters: u32::try_from(characters).map_err(|_| QueryError::MalformedRow {
                column: "characters",
            })?,
            source_id: row.get(8)?,
            score: 0.0,
        };
        by_id.insert(id, hit);
    }
    let mut hits = Vec::with_capacity(ranked.len());
    for (id, score) in ranked {
        let mut hit = by_id.remove(id).ok_or(QueryError::MissingChunk(*id))?;
        hit.score = *score;
        hits.push(hit);
    }
    Ok(hits)
}

/// [`materialize`] without the row body: the interleaver needs only
/// `id`/`document_id`/`score`.
///
/// The light `chunks` projection keeps the ranked order and still reports a
/// ranked id that has no row as [`QueryError::MissingChunk`], exactly like
/// [`materialize`]; only the columns that would be discarded are never read.
/// A ranked row this projection discards is therefore never decoded, so
/// [`QueryError::MalformedRow`] is not raised for it: that error reaches a
/// caller only for the rows [`materialize`] is later handed.
pub(crate) fn rank_rows(
    db: &Connection,
    ranked: &[(i64, f64)],
) -> Result<Vec<RankedRow>, QueryError> {
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<Value> = ranked.iter().map(|(id, _)| Value::Int(*id)).collect();
    let ids_json = compact_json(&Value::Array(ids));
    let mut statement = db.prepare_cached(CHUNK_DOCUMENTS_SQL)?;
    let mut rows = statement.query([ids_json])?;
    let mut by_id = HashMap::with_capacity(ranked.len());
    while let Some(row) = rows.next()? {
        by_id.insert(row.get::<_, i64>(0)?, row.get::<_, i64>(1)?);
    }
    let mut ranked_rows = Vec::with_capacity(ranked.len());
    for (id, score) in ranked {
        let document_id = *by_id.get(id).ok_or(QueryError::MissingChunk(*id))?;
        ranked_rows.push(RankedRow {
            id: *id,
            document_id,
            score: *score,
        });
    }
    Ok(ranked_rows)
}

#[cfg(test)]
mod tests {
    use super::{
        decode_idfs, pruned_sql, quoted_phrases, sql_limit, top_idf_indices, BASE_SQL, PRUNE_NEEDLE,
    };

    #[test]
    fn phrases_keep_doubled_quotes() {
        // CPython: re.findall(r'"((?:""|[^"])*)"', '"a""b"') == ['a""b'].
        assert_eq!(quoted_phrases(r#""a""b""#), vec!["a\"\"b".to_owned()]);
        // CPython: the unterminated quote and the missing quote both yield [].
        assert!(quoted_phrases("\"unterminated").is_empty());
        assert!(quoted_phrases("no quotes here").is_empty());
    }

    #[test]
    fn pruning_rewrites_only_the_expected_fragment() {
        let pruned = pruned_sql();
        assert_eq!(pruned.matches("+rowid IN").count(), 1);
        assert!(pruned.contains("WHERE chunk_fts MATCH ?) ORDER BY score,rowid LIMIT ?)"));
        assert!(BASE_SQL.contains("MATERIALIZED"));
        assert!(BASE_SQL.ends_with("ORDER BY score,rowid"));
        assert_eq!(BASE_SQL.matches(PRUNE_NEEDLE).count(), 1);
    }

    #[test]
    fn idfs_skip_the_leading_double() {
        let mut blob = Vec::new();
        for value in [7.5_f64, 1.0, 2.0] {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        assert_eq!(decode_idfs(&blob).expect("decodes"), vec![1.0, 2.0]);
        assert!(decode_idfs(&[0, 1, 2]).is_err());
        assert_eq!(decode_idfs(&[]).expect("empty"), Vec::<f64>::new());
    }

    #[test]
    fn a_limit_above_i64_max_saturates_instead_of_wrapping_negative() {
        // SQLite reads a negative LIMIT as "no limit": binding `usize as i64`
        // would turn a huge bounded request into an unbounded one.  The
        // saturation keeps it a positive, bounded request.
        assert_eq!(sql_limit(0), 0);
        assert_eq!(sql_limit(10), 10);
        assert_eq!(sql_limit(i64::MAX as usize), i64::MAX);
        assert_eq!(sql_limit(usize::MAX), i64::MAX);
        assert_eq!(sql_limit(i64::MAX as usize + 1), i64::MAX);
    }

    #[test]
    fn selection_is_stable_and_takes_fifty_five_percent() {
        let idfs = [1.0, 3.0, 3.0, 2.0, 0.5, 0.5, 0.5, 0.5, 0.5];
        assert_eq!(top_idf_indices(&idfs), vec![1, 2, 3, 0, 4]);
    }
}
