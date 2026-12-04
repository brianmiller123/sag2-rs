//! Gate A: `CorpusIndex.retrieve` (`sag2.py:454-549`).
//!
//! Every SQL string, the pruning boundary and the `chunks` materialisation are
//! copied from the reference implementation; design §13.4 makes the SQL text
//! itself part of the contract (`MATERIALIZED` and `+rowid` are load-bearing).

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::{params, Connection, OptionalExtension};
use sag2_json::{compact_json, Value};
use sha2::{Digest, Sha256};

/// The ranking query (`sag2.py:484-490`), byte for byte.
pub const BASE_SQL: &str = concat!(
    "WITH top_hits AS MATERIALIZED (",
    "SELECT rowid,sag_bm25(chunk_fts,?,2,2,1) AS score FROM chunk_fts ",
    "WHERE chunk_fts MATCH ? ",
    "AND rowid NOT IN (SELECT value FROM json_each(?)) ",
    "ORDER BY score,rowid LIMIT ?) SELECT rowid,score FROM top_hits ORDER BY score,rowid"
);

/// The suffix the pruning substitution and both scoped statements replace.
///
/// One constant, not three copies of the literal: if [`BASE_SQL`]'s tail
/// changes, every derivation must fail together rather than silently missing
/// the anchor.
const PRUNE_NEEDLE: &str = "ORDER BY score,rowid LIMIT ?)";
const PRUNE_REPLACEMENT: &str = "AND +rowid IN (SELECT rowid FROM chunk_fts WHERE chunk_fts \
                                 MATCH ?) ORDER BY score,rowid LIMIT ?)";

/// The per-expression statistics blob (`sag2.py:487-492`).
pub const SAG_STATS_SQL: &str =
    "SELECT sag_stats(chunk_fts) FROM chunk_fts WHERE chunk_fts MATCH ? LIMIT 1";

const CHUNKS_SQL: &str = "SELECT id,document_id,title,heading,content,full_doc,spans,characters,\
                          source_id FROM chunks WHERE id IN (SELECT value FROM json_each(?))";

/// The contentless projection: `start_char`/`end_char` replace the row body
/// (`sag2.py:236-252`).  The body is materialised from the source file below.
const CHUNKS_CONTENTLESS_SQL: &str =
    "SELECT id,document_id,title,heading,start_char,end_char,spans,characters,\
     source_id FROM chunks WHERE id IN (SELECT value FROM json_each(?))";

/// The projection `retrieve_expansion` needs to interleave on, without the row
/// body (`retrieve.rs` Q-1).
const CHUNK_DOCUMENTS_SQL: &str =
    "SELECT id,document_id FROM chunks WHERE id IN (SELECT value FROM json_each(?))";

/// The distinct-document count behind [`FILES_PAGE_SQL`].
///
/// `chunk_fts` is contentless, so `document_id` comes from the `chunks` join;
/// `COUNT(DISTINCT …)` is the number of files the expression matches, which is
/// the page count's numerator.
pub(crate) const FILES_TOTAL_SQL: &str =
    "SELECT COUNT(DISTINCT c.document_id) FROM chunk_fts JOIN chunks c ON c.id=chunk_fts.rowid \
     WHERE chunk_fts MATCH ? AND chunk_fts.rowid NOT IN (SELECT value FROM json_each(?))";

/// The paged per-file ranking: one row per document, its best chunk by
/// `(score, id)`, ordered by `(score, id)`.
///
/// The `ranked` window runs over every matching chunk (the `matched` CTE is
/// materialised), so a page row's score is that document's best chunk's raw
/// `sag_bm25` value with the base statistics blob — never an aggregate.  The
/// scored expression is the caller's, so a document's best chunk is the same
/// one the unscoped ranking puts first among that document's chunks.
pub(crate) const FILES_PAGE_SQL: &str = concat!(
    "WITH matched AS MATERIALIZED (",
    "SELECT c.id AS id,c.document_id AS document_id,sag_bm25(chunk_fts,?,2,2,1) AS score ",
    "FROM chunk_fts JOIN chunks c ON c.id=chunk_fts.rowid ",
    "WHERE chunk_fts MATCH ? AND chunk_fts.rowid NOT IN (SELECT value FROM json_each(?))",
    "), ranked AS (",
    "SELECT id,score,row_number() OVER (PARTITION BY document_id ORDER BY score,id) AS position ",
    "FROM matched",
    "), top_hits AS MATERIALIZED (",
    "SELECT id,score FROM ranked WHERE position=1 ORDER BY score,id LIMIT ? OFFSET ?",
    ") SELECT id,score FROM top_hits ORDER BY score,id"
);

/// The boundary [`FILES_PAGE_SQL`]'s scoped variant inserts its predicate at.
const FILES_PAGE_NEEDLE: &str = "), ranked AS (";

/// One contentless index document, read and verified against
/// `source_files.sha256`.
///
/// This is the index-side half of the facade's citation type (`S7-4`): the
/// stored relative `path`, the `sha256` the index recorded as `version`, and the
/// whole file decoded as UTF-8.  The read goes through the same code the
/// retrieval materialiser uses, so a file deleted since the build is
/// [`QueryError::SourceIo`], one whose bytes moved is
/// [`QueryError::SourceChanged`], one the stored path escapes is
/// [`QueryError::SourcePath`], and one that is not UTF-8 is
/// [`QueryError::SourceNotUtf8`] — never a lossy read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDocument {
    /// `source_files.path`: the relative path the builder stored.
    pub path: String,
    /// `source_files.sha256`: the lowercase hex digest of the file's bytes at
    /// build time.
    pub version: String,
    /// The whole file, decoded as UTF-8.
    pub content: String,
}

/// One row of a contentless index's `source_files` path map.
///
/// This is the identity a file tool resolves a path against (`S7-5`): the
/// document id the index assigned, the stored relative path, and the
/// `source_files.sha256` under which the build recorded the bytes.  It is the
/// [`SourceDocument`] identity without the body read, so a tool can enumerate
/// the indexed files without opening any of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    /// The document id the builder assigned.
    pub document_id: i64,
    /// `source_files.path`: the relative path the builder stored.
    pub path: String,
    /// `source_files.sha256`: the lowercase hex digest of the file's bytes at
    /// build time.
    pub version: String,
}

/// The path map projection behind [`SourceFile`], in stable file order.
pub(crate) const SOURCE_FILE_ROWS_SQL: &str =
    "SELECT document_id, path, sha256 FROM source_files ORDER BY path";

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

impl Hit {
    /// The 1-based `(line, column)` of this hit's first span in `characters`.
    ///
    /// `characters` must be the document text the hit's spans index — the
    /// source the index chunked — so the result is the editor position of the
    /// citation.  Columns are code points, matching the span unit; a hit with
    /// no spans reports `(1, 1)`, and a span past the supplied text clamps to
    /// its end (see [`sag2_core::line_column`]).
    pub fn line_column(&self, characters: &[char]) -> (usize, usize) {
        let offset = self
            .spans
            .first()
            .map_or(0, |span| usize::try_from(span.0).unwrap_or(usize::MAX));
        sag2_core::line_column(characters, offset)
    }

    /// The document text this hit's spans index, when the index materialised
    /// the whole document.
    ///
    /// A materialised index stores `full_doc` as `"{title}\n{text}"`
    /// (`build.rs`'s `PreparedDocument`), while the spans are offsets into
    /// `text` alone.  This returns that `text`; a contentless index stores no
    /// `full_doc`, so the caller reads the source file instead
    /// ([`SourceDocument`]).
    pub fn document_text(&self) -> Option<&str> {
        let full_doc = self.full_doc.as_deref()?;
        full_doc
            .strip_prefix(self.title.as_str())
            .and_then(|rest| rest.strip_prefix('\n'))
    }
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

/// Where a per-file page sits in the result set (`W/core/src/store.rs:2645-2702`).
///
/// `page` is 1-based and clamped to the last page, so a caller that walks
/// `1..=pages` never asks for an empty page after the first; an expression
/// with no matching document reports `total = 0`, `page = 1`.  `page_size` is
/// the effective size: the requested size, at least one, because a `LIMIT 0`
/// page would be empty for every input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchPagination {
    /// The number of distinct documents the expression matches in scope.
    pub total: usize,
    /// The effective 1-based page.
    pub page: usize,
    /// The effective page size.
    pub page_size: usize,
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
    /// The scope's ascending, de-duplicated document ids, or `None` for the
    /// whole corpus.
    pub(crate) scope: Option<Arc<[i64]>>,
    /// `compact_json` of `scope`, the scope predicate's parameter.  `None`
    /// binds SQL `NULL`, which the predicate admits every row for.
    pub(crate) scope_json: Option<String>,
}

impl RankRequest {
    pub(crate) fn new(expression: &str, excluded: &BTreeSet<i64>, limit: usize) -> Self {
        let excluded: Arc<[i64]> = excluded.iter().copied().collect::<Vec<i64>>().into();
        let excluded_json = id_set_json(excluded.as_ref());
        RankRequest {
            expression: Arc::from(expression),
            excluded,
            excluded_json,
            limit,
            scope: None,
            scope_json: None,
        }
    }

    /// Restrict the ranking to `ids`, canonicalised ascending and unique.
    ///
    /// An empty list is a real scope that admits no row, not "no filter"; the
    /// caller that wants the whole corpus leaves the field `None` (this
    /// method is only called when a scope was asked for).
    pub(crate) fn with_scope(mut self, ids: &[i64]) -> Self {
        let (ids, json) = crate::scope::canonical(ids);
        self.scope = Some(ids);
        self.scope_json = Some(json);
        self
    }

    /// The functional key of one ranking: everything `rank` reads from its
    /// arguments.  Reader identity is not part of it, because it cannot change
    /// the rows or their order.  The scope is part of it because it changes the
    /// candidate set; its `Arc<[i64]>` content is the identity.
    pub(crate) fn key(&self, term: Option<&str>) -> RankKey {
        RankKey {
            expression: Arc::clone(&self.expression),
            excluded: Arc::clone(&self.excluded),
            limit: self.limit,
            term: term.map(Arc::from),
            scope: self.scope.clone(),
        }
    }
}

/// `(expression, sorted excluded ids, limit, term, scope)` (`sag2.py:499`).
///
/// The variable-length parts are `Arc`-shared, so a clone is reference-count
/// bumps, never a string or vector copy.  `Arc<str>`/`Arc<[i64]>` compare and
/// hash by content, so `term: None` and `term: Some("")` stay distinct, and a
/// scoped ranking never shares an entry with its unscoped twin.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct RankKey {
    expression: Arc<str>,
    excluded: Arc<[i64]>,
    limit: usize,
    term: Option<Arc<str>>,
    scope: Option<Arc<[i64]>>,
}

/// `compact_json` of an ascending id list, the `json_each(?)` parameter shape.
///
/// The excluded set and the scope id list are both passed to SQLite this way:
/// the function keeps the two call sites byte-identical in their encoding.
pub(crate) fn id_set_json(ids: &[i64]) -> String {
    compact_json(&Value::Array(ids.iter().copied().map(Value::Int).collect()))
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
    /// The ranked id has no `chunks` row (Python would raise `KeyError`).
    MissingChunk(i64),
    /// A contentless index has no `source_files` row for a document
    /// (`sag2.py:541`); the reference would raise `TypeError` on `None`.
    SourceMissing {
        /// The document the retrieval asked for.
        document_id: i64,
    },
    /// The index names a source location the reader refuses.
    ///
    /// `source_files.path` is confined to the source tree: the value must be
    /// relative, without a `..` component, and it must name a regular file.
    /// The reference joins the value with `Path.__truediv__` (`sag2.py:541`),
    /// so an absolute value replaces the tree and a `..` walks out of it: an
    /// index from someone else could make `search` read any file, serve one
    /// whose digest it records, or tell whether another exists and what it
    /// holds.  The refusal comes before any filesystem access, so it answers
    /// none of that.  A symlinked file stays readable exactly as the builder
    /// reads it at build time: read-time equals build-time.  The check is on
    /// the stored value's components, and a symlink is followed exactly as at
    /// build time, so a link can lead out of the tree only when the tree
    /// already contains such a link.  This is a documented divergence from the
    /// reference (`tools/differential/README.md`).
    SourcePath {
        /// The location the index names: the source tree joined with the
        /// stored value.
        path: PathBuf,
    },
    /// A contentless index's source file could not be read — deleted, moved, or
    /// unreadable (`path.read_bytes()`, `sag2.py:542`).
    SourceIo {
        /// The path the reader resolved (`source_dir / source_files.path`).
        path: PathBuf,
        /// The underlying I/O error.
        error: std::io::Error,
    },
    /// A source file no longer hashes to the digest `source_files` recorded.
    ///
    /// The reference raises `ValueError("Source changed since indexing; rebuild
    /// the index: <path>")` (`sag2.py:544-546`); the message is the reference's,
    /// so the two implementations name the same remedy.
    SourceChanged {
        /// The path the reader resolved.
        path: PathBuf,
    },
    /// A source file is not valid UTF-8, which the reference refuses at
    /// `read_bytes().decode("utf-8")` (`sag2.py:355`).  Never lossy.
    SourceNotUtf8 {
        /// The path the reader resolved.
        path: PathBuf,
    },
    /// `chunks.spans` is malformed: an end past the source, or `start > end`.
    ///
    /// The reference slices with Python's `source[start:end]`
    /// (`chunking.py:53-60`), which silently clamps an over-long end and returns
    /// `""` when `start > end`; the port refuses instead of serving a chunk the
    /// source cannot produce.  A negative span is refused earlier as
    /// [`MalformedRow`](Self::MalformedRow) because `Vec<(u64, u64)>` cannot
    /// carry it, whereas Python would index from the end.  Both are the
    /// documented divergence in `tools/differential/README.md`.
    SourceSpans {
        /// The `chunks.id` whose spans are out of range.
        id: i64,
        /// The offending span start (code points).
        start: u64,
        /// The offending span end (code points).
        end: u64,
        /// The source length in code points.
        characters: u64,
    },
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
    /// A path scope was requested from an index that stores no path map.
    ///
    /// `source_files` exists only for a contentless (`source_dir`) build; a
    /// materialised index stores no `path` column, so neither `--path` nor
    /// `--exclude` has a value to resolve.  Refusing is the only honest
    /// answer: ignoring the filter would widen the result, and reporting zero
    /// hits would hide the unsupported request.
    ScopeUnsupported,
    /// An `--exclude` value is not a valid glob pattern.
    ScopePattern {
        /// The pattern the caller supplied.
        pattern: String,
        /// What the matcher reported.
        reason: String,
    },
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
            QueryError::SourceMissing { document_id } => write!(
                formatter,
                "source_files has no row for document {document_id}; the index cannot \
                 rebuild this chunk's text"
            ),
            QueryError::SourcePath { path } => write!(
                formatter,
                "refusing to read {}: the index names a source outside the source tree \
                 or one that is not a regular file; rebuild the index from sources \
                 inside the tree",
                path.display()
            ),
            QueryError::SourceIo { path, error } => write!(
                formatter,
                "cannot read the source file {}: {error}",
                path.display()
            ),
            QueryError::SourceChanged { path } => write!(
                formatter,
                "Source changed since indexing; rebuild the index: {}",
                path.display()
            ),
            QueryError::SourceNotUtf8 { path } => {
                write!(formatter, "{} is not valid UTF-8", path.display())
            }
            QueryError::SourceSpans {
                id,
                start,
                end,
                characters,
            } => write!(
                formatter,
                "chunks.spans of chunk {id} points outside the source \
                 ({start}..{end} of {characters} characters)"
            ),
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
            QueryError::ScopeUnsupported => write!(
                formatter,
                "this index stores no path map (source_files); a path or exclude \
                 scope needs a contentless (source_dir) index"
            ),
            QueryError::ScopePattern { pattern, reason } => {
                write!(formatter, "invalid exclude pattern {pattern:?}: {reason}")
            }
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
///
/// `sag_stats` builds the blob with `memcpy` from C `double`s
/// (`vendor/sag_rank.c:rankStats`), so it is in the host's **native** byte
/// order — the same order Python's `struct` default and the reference's
/// `f64::from_ne_bytes` (`W/core/src/store.rs:2951`) use.  A little-endian
/// decode was correct only on little-endian hosts.
pub(crate) fn decode_idfs(blob: &[u8]) -> Result<Vec<f64>, QueryError> {
    if !blob.len().is_multiple_of(8) {
        return Err(QueryError::InvalidRankStats);
    }
    let values: Vec<f64> = blob
        .as_chunks::<8>()
        .0
        .iter()
        .map(|bytes| f64::from_ne_bytes(*bytes))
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

/// Positional bindings for [`run_query`].
pub(crate) struct QueryBindings<'a> {
    pub(crate) stats: &'a [u8],
    pub(crate) query: &'a str,
    pub(crate) excluded_json: &'a str,
    pub(crate) limit: usize,
    pub(crate) subset: Option<&'a str>,
    pub(crate) scope: Option<&'a str>,
}

/// Run one ranking query and collect `(rowid, score)` in result order.
///
/// `bindings.scope` is the scope predicate's parameter: `None` binds SQL
/// `NULL` (the predicate then admits every row) and is only ever passed with
/// the scoped statement, never with [`BASE_SQL`].
pub(crate) fn run_query(
    db: &Connection,
    sql: &str,
    bindings: &QueryBindings<'_>,
) -> Result<Vec<(i64, f64)>, rusqlite::Error> {
    let limit = sql_limit(bindings.limit);
    let mut statement = db.prepare_cached(sql)?;
    let mut rows = match (bindings.subset, bindings.scope) {
        (None, None) => statement.query(params![
            bindings.stats,
            bindings.query,
            bindings.excluded_json,
            limit
        ])?,
        (None, Some(scope)) => statement.query(params![
            bindings.stats,
            bindings.query,
            bindings.excluded_json,
            scope,
            limit
        ])?,
        (Some(subset), None) => statement.query(params![
            bindings.stats,
            bindings.query,
            bindings.excluded_json,
            subset,
            limit
        ])?,
        (Some(subset), Some(scope)) => statement.query(params![
            bindings.stats,
            bindings.query,
            bindings.excluded_json,
            subset,
            scope,
            limit
        ])?,
    };
    let mut ranked = Vec::new();
    while let Some(row) = rows.next()? {
        ranked.push((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?));
    }
    Ok(ranked)
}

/// Replace `needle` in `haystack` exactly once, failing loudly otherwise.
///
/// The scoped statements are derived from [`BASE_SQL`] / [`FILES_PAGE_SQL`] at
/// first use.  An unchecked replacement that misses its anchor returns an
/// un-rewritten statement, which then fails at bind time with an opaque
/// parameter-count error.  This names the derivation and the anchor instead.
fn replace_once(haystack: &str, needle: &str, replacement: &str, statement: &str) -> String {
    let occurrences = haystack.matches(needle).count();
    assert_eq!(
        occurrences, 1,
        "{statement}: anchor {needle:?} occurs {occurrences} times in the base SQL, expected once"
    );
    haystack.replacen(needle, replacement, 1)
}

/// The 1-based positional parameter that follows `bound` already-bound values.
const fn slot_after(bound: usize) -> usize {
    bound + 1
}

/// Positional slots of the scoped statements, derived from the bind order.
///
/// Base: `stats, expression, excluded, scope, limit`.
const BASE_SCOPE_SLOT: usize = slot_after(3);
const BASE_LIMIT_SLOT: usize = slot_after(BASE_SCOPE_SLOT);
/// Pruned: `stats, expression, excluded, subset, scope, limit`.
const PRUNED_SCOPE_SLOT: usize = slot_after(4);
const PRUNED_LIMIT_SLOT: usize = slot_after(PRUNED_SCOPE_SLOT);
/// Files total: `expression, excluded, scope`.
const FILES_TOTAL_SCOPE_SLOT: usize = slot_after(2);
/// Files page: `stats, expression, excluded, scope, limit, offset`.
const FILES_PAGE_SCOPE_SLOT: usize = slot_after(3);

/// The pruning variant of [`BASE_SQL`] with the unselected phrases excluded.
pub(crate) fn pruned_sql() -> String {
    replace_once(BASE_SQL, PRUNE_NEEDLE, PRUNE_REPLACEMENT, "pruned_sql")
}

/// The scope predicate with its parameter slot filled in (`S4-5`).
///
/// `rowid` is the rowid expression of the statement the predicate is inserted
/// into: `rowid` for the base statements, `chunk_fts.rowid` when the statement
/// joins the FTS table.  `+rowid` is load-bearing: without the unary `+`,
/// SQLite may treat the predicate as an indexed lookup on the FTS rowid
/// instead of a filter after the match.  The `?N IS NULL` branch is what lets
/// the scoped statement be prepared once and serve both a scoped bind and its
/// unscoped twin.
fn scope_predicate(index: usize, rowid: &str) -> String {
    format!(
        "AND (?{index} IS NULL OR +{rowid} IN (SELECT id FROM chunks WHERE document_id IN \
         (SELECT value FROM json_each(?{index})))) "
    )
}

/// [`BASE_SQL`] plus the scope predicate before `ORDER BY score,rowid LIMIT`.
///
/// The text is built from `BASE_SQL`, so `BASE_SQL` and `PRUNE_NEEDLE` stay
/// byte-exact (the SQL text is part of the contract).  Parameters are
/// `stats, expression, excluded, scope, limit`.
pub(crate) fn scoped_base_sql() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        let replacement = format!(
            "{}ORDER BY score,rowid LIMIT ?{BASE_LIMIT_SLOT})",
            scope_predicate(BASE_SCOPE_SLOT, "rowid")
        );
        replace_once(BASE_SQL, PRUNE_NEEDLE, &replacement, "scoped_base_sql")
    });
    SQL.as_str()
}

/// The pruning variant of [`scoped_base_sql`].
///
/// The scope predicate follows the pruning's subset predicate, both before
/// `ORDER BY ... LIMIT`; parameters are
/// `stats, expression, excluded, subset, scope, limit`.
pub(crate) fn scoped_pruned_sql() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        let replacement = format!(
            "{}ORDER BY score,rowid LIMIT ?{PRUNED_LIMIT_SLOT})",
            scope_predicate(PRUNED_SCOPE_SLOT, "rowid")
        );
        replace_once(
            &pruned_sql(),
            PRUNE_NEEDLE,
            &replacement,
            "scoped_pruned_sql",
        )
    });
    SQL.as_str()
}

/// [`FILES_TOTAL_SQL`] plus the scope predicate before its end.
///
/// Parameters are `expression, excluded, scope`.
pub(crate) fn scoped_files_total_sql() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        format!(
            "{FILES_TOTAL_SQL} {}",
            scope_predicate(FILES_TOTAL_SCOPE_SLOT, "chunk_fts.rowid").trim_end()
        )
    });
    SQL.as_str()
}

/// [`FILES_PAGE_SQL`] plus the scope predicate inside its `matched` CTE.
///
/// The predicate sits in the CTE's `WHERE`, before the ranking, so the window
/// and the page's `total` both see only the scoped candidate set.  Parameters
/// are `stats, expression, excluded, scope, limit, offset`.
pub(crate) fn scoped_files_page_sql() -> &'static str {
    static SQL: LazyLock<String> = LazyLock::new(|| {
        let replacement = format!(
            " {}), ranked AS (",
            scope_predicate(FILES_PAGE_SCOPE_SLOT, "chunk_fts.rowid").trim_end()
        );
        replace_once(
            FILES_PAGE_SQL,
            FILES_PAGE_NEEDLE,
            &replacement,
            "scoped_files_page_sql",
        )
    });
    SQL.as_str()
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

/// Materialises chunk bodies for one query, reading a `source_dir` index's text
/// from the source tree.
///
/// A materialised index needs no state: the row already carries `content`.
/// A contentless one (`sag2.py:533-558`) reads each document's source file once
/// per query, verifies it against `source_files.sha256`, and rebuilds each chunk
/// from the document's code points with [`sag2_core::source_content_from`] —
/// never with a second slicer.
///
/// The unit is `document_id`, as in `_retrieve_snapshot` (`sag2.py:536-545`), so
/// a document is read once and its code points decode once for every hit it
/// contributes.  [`Materializer::materialize`] groups the ranked rows by
/// document and fills all of one document's hits before touching the next, so
/// the buffer is the **current** document only: a query that hits many large
/// documents never holds their text at once.  Every public entry point
/// materialises its rows exactly once per `Session` (`retrieve`,
/// `retrieve_with_decision` in `pool.rs` and `retrieve_expansion` in
/// `expand.rs`), which is
/// what keeps "one read per document per query" true.
pub(crate) struct Materializer<'a> {
    /// The source tree, or `None` for a materialised index.
    source_dir: Option<&'a Path>,
    /// The document being materialised, as code points (the slicing unit).
    /// Reused between documents and released when the query's last document is
    /// filled.
    characters: Vec<char>,
    /// How many source files were read (the "one read per document per query"
    /// probe).
    #[cfg(test)]
    reads: usize,
}

impl<'a> Materializer<'a> {
    /// A materialiser for a materialised index (`source_dir = None`) or a
    /// contentless one.
    pub(crate) fn new(source_dir: Option<&'a Path>) -> Self {
        Materializer {
            source_dir,
            characters: Vec::new(),
            #[cfg(test)]
            reads: 0,
        }
    }

    /// How many source files this query read (`#[cfg(test)]`).
    #[cfg(test)]
    pub(crate) fn reads(&self) -> usize {
        self.reads
    }

    /// The code points this materialiser is holding (`#[cfg(test)]`): `0`
    /// between documents and after the query, never the whole hit set.
    #[cfg(test)]
    pub(crate) fn buffered_characters(&self) -> usize {
        self.characters.len()
    }

    /// `sag2.py:525-532`: read the `chunks` rows for `ranked` and attach scores.
    ///
    /// The contentless branch replaces the row body with the source text
    /// (`sag2.py:533-558`): those hits carry `full_doc = None` and a `content`
    /// rebuilt from `spans`.
    pub(crate) fn materialize(
        &mut self,
        db: &Connection,
        ranked: &[(i64, f64)],
    ) -> Result<Vec<Hit>, QueryError> {
        if ranked.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<Value> = ranked.iter().map(|(id, _)| Value::Int(*id)).collect();
        let ids_json = compact_json(&Value::Array(ids));
        let sql = match self.source_dir {
            None => CHUNKS_SQL,
            Some(_) => CHUNKS_CONTENTLESS_SQL,
        };
        let mut statement = db.prepare_cached(sql)?;
        let mut rows = statement.query([ids_json])?;
        let mut hits: Vec<Hit> = Vec::with_capacity(ranked.len());
        // Hit positions per document, in first-row order.  Only these indices
        // are held; the bodies are filled after all rows are decoded, one
        // document at a time.
        let mut groups: Vec<(i64, Vec<usize>)> = Vec::new();
        let mut group_of: HashMap<i64, usize> = HashMap::new();
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let document_id: i64 = row.get(1)?;
            let spans: String = row.get(6)?;
            let spans: Vec<(u64, u64)> = serde_json::from_str(&spans)
                .map_err(|_| QueryError::MalformedRow { column: "spans" })?;
            let characters: i64 = row.get(7)?;
            let (content, full_doc) = match self.source_dir {
                None => (row.get(4)?, Some(row.get(5)?)),
                Some(_) => (String::new(), None),
            };
            if self.source_dir.is_some() {
                let group = *group_of.entry(document_id).or_insert_with(|| {
                    groups.push((document_id, Vec::new()));
                    groups.len() - 1
                });
                groups[group].1.push(hits.len());
            }
            hits.push(Hit {
                id,
                document_id,
                title: row.get(2)?,
                heading: row.get(3)?,
                content,
                full_doc,
                spans,
                characters: u32::try_from(characters).map_err(|_| QueryError::MalformedRow {
                    column: "characters",
                })?,
                source_id: row.get(8)?,
                score: 0.0,
            });
        }
        // Close the row stream before the per-document `source_files` lookups:
        // they issue another statement on the same connection while the bodies
        // are filled below.
        drop(rows);
        for (document_id, positions) in groups {
            self.read_document(db, document_id)?;
            {
                let characters = &self.characters;
                for position in positions {
                    let hit = &mut hits[position];
                    hit.content = source_body(characters, hit.id, &hit.spans)?;
                }
            }
            self.characters.clear();
        }
        // The last document's buffer is not part of the result: release it so
        // the query holds no document text once materialisation is over.
        self.characters = Vec::new();
        let mut by_id: HashMap<i64, Hit> = hits.into_iter().map(|hit| (hit.id, hit)).collect();
        let mut ordered = Vec::with_capacity(ranked.len());
        for (id, score) in ranked {
            let mut hit = by_id.remove(id).ok_or(QueryError::MissingChunk(*id))?;
            hit.score = *score;
            ordered.push(hit);
        }
        Ok(ordered)
    }

    /// Read and verify one document's source file (`sag2.py:541-547`), leaving
    /// its code points in `self.characters`.
    fn read_document(&mut self, db: &Connection, document_id: i64) -> Result<(), QueryError> {
        let root = self
            .source_dir
            .expect("a contentless materializer has a source directory");
        let document = read_document_source(root, db, document_id)?;
        #[cfg(test)]
        {
            self.reads += 1;
        }
        // `Chars` reports `(byte_len.div_ceil(4), byte_len)`, so `extend`
        // reserves the conservative lower bound and may grow to the file's own
        // byte length at most (four bytes per code point).  The buffer is
        // reused between documents, so a query allocates at most one
        // document's worth.
        self.characters.clear();
        self.characters.extend(document.content.chars());
        Ok(())
    }
}

/// Read one contentless document through the stored, sha256-verified path.
///
/// The single read path behind both [`Materializer`] and the public
/// [`SourceDocument`] entry point: the `source_files` row supplies the relative
/// path and the expected digest, [`confined_to_tree`] refuses a path that
/// escapes, [`read_source`] bounds the read, and the digest and UTF-8 are
/// checked before anything is returned.
pub(crate) fn read_document_source(
    source_dir: &Path,
    db: &Connection,
    document_id: i64,
) -> Result<SourceDocument, QueryError> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT path, sha256 FROM source_files WHERE document_id = ?1",
            [document_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (relative, expected) = row.ok_or(QueryError::SourceMissing { document_id })?;
    let path = source_dir.join(&relative);
    if !confined_to_tree(&relative) {
        return Err(QueryError::SourcePath { path });
    }
    let bytes = read_source(&path)?;
    if sha256_hex(&bytes) != expected {
        return Err(QueryError::SourceChanged { path });
    }
    let content = String::from_utf8(bytes).map_err(|_| QueryError::SourceNotUtf8 { path })?;
    Ok(SourceDocument {
        path: relative,
        version: expected,
        content,
    })
}

/// Whether a `source_files.path` value stays inside the source tree by its own
/// components: not empty, and no prefix, root or `..` component.  `.` and the
/// ordinary components resolve inside the tree whatever surrounds it.
fn confined_to_tree(relative: &str) -> bool {
    !relative.is_empty()
        && Path::new(relative)
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

/// The most a source read reserves up front, whatever the file announces.
const SOURCE_RESERVE_LIMIT: u64 = 8 * 1024 * 1024;

/// Read a source file without trusting its announced length.
///
/// Anything but a regular file is [`QueryError::SourcePath`] before a byte is
/// read: a directory, a device or a FIFO announces no length to bound the read
/// and can return data without end.  Its kind is read from the path before the
/// open: opening a FIFO that has no writer blocks in the kernel, so a check on
/// the open handle would never run.  [`fs::metadata`] follows symlinks, so a
/// link to a FIFO is refused the same way, and a link to a regular file is read
/// through, exactly as the builder reads it at build time — the check is on
/// the stored value's components, so a link can lead out of the tree only when
/// the tree already contains such a link.  The handle's metadata is checked
/// again after the open; the two calls are not one step, so a file replaced by
/// a FIFO between them still blocks on the open.  At most the announced length
/// plus one byte is read; a file whose length changed between the handle's
/// metadata and the read is [`QueryError::SourceChanged`], like one whose
/// digest moved.
fn read_source(path: &Path) -> Result<Vec<u8>, QueryError> {
    let unreadable = |error| QueryError::SourceIo {
        path: path.to_path_buf(),
        error,
    };
    // Before the open, not after it: a FIFO with no writer blocks in `open`.
    let kind = fs::metadata(path).map_err(unreadable)?.file_type();
    if !kind.is_file() {
        return Err(QueryError::SourcePath {
            path: path.to_path_buf(),
        });
    }
    let file = File::open(path).map_err(unreadable)?;
    let metadata = file.metadata().map_err(unreadable)?;
    if !metadata.file_type().is_file() {
        return Err(QueryError::SourcePath {
            path: path.to_path_buf(),
        });
    }
    let announced = metadata.len();
    // Reserve what the file announces, as `fs::read` does, but never trust a
    // size beyond what a document has: the digest is checked only afterwards.
    let mut bytes = Vec::with_capacity(announced.min(SOURCE_RESERVE_LIMIT) as usize);
    file.take(announced.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() as u64 != announced {
        return Err(QueryError::SourceChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(bytes)
}

/// The chunk body a contentless row's spans select from one document's code
/// points.
///
/// The spans are bounds-checked against the document before slicing: the
/// reference clamps, inverts and negatively indexes malformed spans
/// (`sag2.py:533-558`), the port refuses with [`QueryError::SourceSpans`] rather
/// than inventing a body.
fn source_body(characters: &[char], id: i64, spans: &[(u64, u64)]) -> Result<String, QueryError> {
    let length = characters.len() as u64;
    let mut ranges = Vec::with_capacity(spans.len());
    for &(start, end) in spans {
        if start > end || end > length {
            return Err(QueryError::SourceSpans {
                id,
                start,
                end,
                characters: length,
            });
        }
        ranges.push((
            usize::try_from(start).unwrap_or(usize::MAX),
            usize::try_from(end).unwrap_or(usize::MAX),
        ));
    }
    Ok(sag2_core::source_content_from(characters, &ranges))
}

/// The lowercase hex sha256 of `bytes`, the form `source_files.sha256` stores.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// [`Materializer::materialize`] without the row body: the interleaver needs only
/// `id`/`document_id`/`score`.
///
/// The light `chunks` projection keeps the ranked order and still reports a
/// ranked id that has no row as [`QueryError::MissingChunk`], exactly like
/// [`Materializer::materialize`]; only the columns that would be discarded are never read.
/// A ranked row this projection discards is therefore never decoded, so
/// [`QueryError::MalformedRow`] is not raised for it: that error reaches a
/// caller only for the rows [`Materializer::materialize`] is later handed.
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
        decode_idfs, pruned_sql, quoted_phrases, scoped_base_sql, scoped_files_page_sql,
        scoped_files_total_sql, scoped_pruned_sql, sha256_hex, sql_limit, top_idf_indices, Hit,
        Materializer, BASE_LIMIT_SLOT, BASE_SCOPE_SLOT, BASE_SQL, FILES_PAGE_SCOPE_SLOT,
        FILES_TOTAL_SCOPE_SLOT, PRUNED_LIMIT_SLOT, PRUNED_SCOPE_SLOT, PRUNE_NEEDLE,
    };

    /// A materialised hit's `full_doc` carries the `"{title}\n"` prefix the
    /// spans do not, so the citation offsets into `document_text()` — never
    /// into `full_doc`, which would put the first body line on line 2.
    #[test]
    fn a_hit_cites_its_first_span_inside_the_document_text() {
        let hit = Hit {
            id: 7,
            document_id: 1,
            title: "Title".to_owned(),
            heading: String::new(),
            content: "cd".to_owned(),
            full_doc: Some("Title\nab\ncd".to_owned()),
            spans: vec![(3, 5)],
            characters: 2,
            source_id: "0".to_owned(),
            score: -1.0,
        };
        let document = hit.document_text().expect("a materialised document");
        assert_eq!(document, "ab\ncd", "the title line is not part of the text");
        let characters: Vec<char> = document.chars().collect();
        assert_eq!(hit.line_column(&characters), (2, 1));

        let contentless = Hit {
            full_doc: None,
            ..hit.clone()
        };
        assert_eq!(contentless.document_text(), None);
        // A contentless caller supplies the source text it read; the helper
        // still cites the piece's own line.
        let source: Vec<char> = "ab\ncd".chars().collect();
        assert_eq!(contentless.line_column(&source), (2, 1));

        let empty = Hit {
            spans: Vec::new(),
            ..contentless
        };
        assert_eq!(empty.line_column(&source), (1, 1));
    }

    /// The highest positional parameter SQLite assigns while scanning `sql` in
    /// order: `?N` claims slot `N`, while a bare `?` takes the next free slot.
    ///
    /// SQLite's parameter count is that highest slot, not the number of `?`
    /// tokens, so this mirrors what `params![…]` must supply.
    fn parameter_slots(sql: &str) -> usize {
        let bytes = sql.as_bytes();
        let mut highest = 0;
        let mut next = 1;
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] != b'?' {
                index += 1;
                continue;
            }
            let mut end = index + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > index + 1 {
                let slot: usize = sql[index + 1..end].parse().expect("ASCII digits parse");
                highest = highest.max(slot);
                next = slot + 1;
            } else {
                highest = highest.max(next);
                next += 1;
            }
            index = end;
        }
        highest
    }

    #[test]
    fn scoped_statements_carry_the_predicate_and_the_bind_shape() {
        let statements: [(&str, &str, usize, &[usize]); 5] = [
            (
                "scoped_base_sql",
                scoped_base_sql(),
                5,
                &[BASE_SCOPE_SLOT, BASE_LIMIT_SLOT],
            ),
            (
                "scoped_pruned_sql",
                scoped_pruned_sql(),
                6,
                &[PRUNED_SCOPE_SLOT, PRUNED_LIMIT_SLOT],
            ),
            (
                "scoped_files_total_sql",
                scoped_files_total_sql(),
                3,
                &[FILES_TOTAL_SCOPE_SLOT],
            ),
            (
                "scoped_files_page_sql",
                scoped_files_page_sql(),
                6,
                &[FILES_PAGE_SCOPE_SLOT],
            ),
            (
                "HAS_MATCH_SCOPED_SQL",
                crate::pool::HAS_MATCH_SCOPED_SQL,
                3,
                &[3],
            ),
        ];
        for (name, sql, binds, numbered) in statements {
            assert!(
                sql.contains("IS NULL OR"),
                "{name} must carry the scope predicate: {sql}"
            );
            assert!(
                sql.contains("json_each("),
                "{name} must bind the scope id list: {sql}"
            );
            assert_eq!(
                parameter_slots(sql),
                binds,
                "{name} placeholder slots must match its {binds} binds: {sql}"
            );
            for slot in numbered {
                assert!(
                    sql.contains(&format!("?{slot}")),
                    "{name} must number its bind slot {slot}: {sql}"
                );
            }
        }
    }

    #[test]
    fn a_missing_derivation_anchor_fails_loudly() {
        let panic = std::panic::catch_unwind(|| {
            super::replace_once("base", "absent", "replacement", "test_statement")
        })
        .expect_err("a missing anchor must panic");
        let message = panic
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_else(|| "non-string panic".to_owned());
        assert!(message.contains("test_statement"), "got {message}");
        assert!(message.contains("absent"), "got {message}");

        let repeated = std::panic::catch_unwind(|| {
            super::replace_once("base base", "base", "replacement", "test_statement")
        });
        assert!(repeated.is_err(), "an ambiguous anchor must panic");
    }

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
        // The round-trip is order-agnostic on a little-endian host: the same
        // fixture passes with the old `from_le_bytes`, so this test does not
        // pin the native-order decision there.  The contract is documented at
        // the writer (`vendor/sag_rank.c`) and the reference reader
        // (`W/core/src/store.rs`), not enforced by this assertion.
        let mut blob = Vec::new();
        for value in [7.5_f64, 1.0, 2.0] {
            // Native order, as `sag_stats` writes the C `double`s.
            blob.extend_from_slice(&value.to_ne_bytes());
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

    /// A contentless DB with two documents of two chunks each.
    fn contentless_db(directory: &std::path::Path) -> rusqlite::Connection {
        for (name, text) in [("a.txt", "abcdef"), ("b.txt", "ghijkl")] {
            std::fs::write(directory.join(name), text).expect("source file");
        }
        let db = rusqlite::Connection::open_in_memory().expect("memory db");
        db.execute_batch(
            "CREATE TABLE chunks (id INTEGER PRIMARY KEY, document_id INTEGER NOT NULL, \
             title TEXT NOT NULL, heading TEXT NOT NULL, start_char INTEGER NOT NULL, \
             end_char INTEGER NOT NULL, spans TEXT NOT NULL, characters INTEGER NOT NULL, \
             source_id TEXT NOT NULL);
             CREATE TABLE source_files (document_id INTEGER PRIMARY KEY, path TEXT NOT NULL, \
             sha256 TEXT NOT NULL);",
        )
        .expect("schema");
        for (id, document_id, path, start, end, text) in [
            (1_i64, 1_i64, "a.txt", 0_i64, 2_i64, "abcdef"),
            (2, 1, "a.txt", 3, 6, "abcdef"),
            (3, 2, "b.txt", 0, 2, "ghijkl"),
        ] {
            db.execute(
                "INSERT INTO chunks VALUES(?,?,?,?,?,?,?,?,?)",
                rusqlite::params![
                    id,
                    document_id,
                    path,
                    "",
                    start,
                    end,
                    format!("[[{start},{end}]]"),
                    text.chars().count() as i64,
                    path
                ],
            )
            .expect("chunk row");
        }
        for (document_id, path, text) in [(1_i64, "a.txt", "abcdef"), (2, "b.txt", "ghijkl")] {
            db.execute(
                "INSERT INTO source_files VALUES(?,?,?)",
                rusqlite::params![document_id, path, sha256_hex(text.as_bytes())],
            )
            .expect("source row");
        }
        db
    }

    #[test]
    fn one_source_read_per_document_per_query() {
        let directory = tempfile::tempdir().expect("temp dir");
        let db = contentless_db(directory.path());
        let mut materializer = Materializer::new(Some(directory.path()));
        // The ranked order interleaves the two documents: each body still comes
        // from one read of its document, and the result keeps the ranked order.
        let hits = materializer
            .materialize(&db, &[(1, 0.0), (3, 0.0), (2, 0.0)])
            .expect("materialise");
        assert_eq!(
            hits.iter()
                .map(|hit| (hit.id, hit.content.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "ab"), (3, "gh"), (2, "def")]
        );
        assert_eq!(
            materializer.reads(),
            2,
            "two chunks of document 1 share one read; document 2 adds one"
        );
        assert_eq!(
            materializer.buffered_characters(),
            0,
            "`retrieve` returns `materialize`'s result directly, so the query \
             holds no document's code points once that call returns"
        );
        let mut next_query = Materializer::new(Some(directory.path()));
        next_query
            .materialize(&db, &[(3, 0.0)])
            .expect("materialise");
        assert_eq!(next_query.reads(), 1, "a new query reads its document once");
        assert_eq!(
            next_query.buffered_characters(),
            0,
            "a finished query releases the document buffer"
        );
    }
}
