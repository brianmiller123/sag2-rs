//! Read-only access to a SAG2 FTS5 index (design §3, Gate A).
//!
//! This is where the SQLite schema, the `Connection` lifetime and the retrieval
//! SQL live (design §2.3); the workspace's other `rusqlite` users (`sag2-cli`,
//! `sag2-linktest`) build the same `bundled` amalgamation, so one
//! `libsqlite3-sys` serves the whole graph.  P0 covers the read path: the
//! corpus signature and the §3.4 open decision table, the cached statistics,
//! and the `retrieve` SQL with its pruning, LRU and epoch semantics.  P1 adds
//! [`CorpusIndex::open`]'s building branch (design §1.4 D1-D3): the Python
//! schema, the signature, the cached seven-key statistics and the
//! `rust_index_metadata` provenance rows.

#![deny(unsafe_code)]
#![deny(missing_docs)]

mod build;
mod cache;
mod expand;
pub mod explore;
mod open;
mod pool;
mod py312;
mod retrieve;
mod scope;
mod signature;
mod statistics;
pub mod walk;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::retrieve::{id_set_json, RankRequest};

pub use build::{
    build_swap, build_swap_with, build_tolerant, build_tolerant_with, build_with,
    update_from_directory, BuildControl, BuildError, BuildHandle, BuildIssue, BuildIssueReason,
    BuildProgress, BuildReport, BuildStage, Document, DocumentIdx, UpdateReport, INSERT_CHUNK_PATH,
};
pub use expand::{
    ExpansionError, ExpansionHit, ExpansionKind, ExpansionQuery, ExpansionTerm, Seed, Selected,
};
pub use open::{
    decide, decide_with_dictionary, default_index_workers, inspect, open, open_readonly,
    open_recorded, recorded_profile, Decision, ExistingIndex, IndexOptions, OpenAction, OpenError,
    OpenOutcome, RebuildPolicy, RebuildReason, RuntimeVersions, ANALYSIS_DICT_KEY,
    ANALYSIS_DICT_NONE, ANALYSIS_KEY, ANALYSIS_VERSION_KEY, FORMAT_VERSION, FORMAT_VERSION_STR,
    JIEBA_DICT_SHA256, MULTILINGUAL_VERSION, RUNTIME_VERSIONS, SAG_RANK_SHA256, SQLITE_VERSION,
    TOKENIZER_VERSION, UCA_KEYS_SHA256, UCA_VERSION, UNICODE_VERSION,
};
pub use pool::{register_rank, QueryOptions, QUERY_CACHE_ENTRIES, QUERY_WORKERS};
pub use py312::sum as py312_sum;
pub use retrieve::{
    Hit, PruningDecision, QueryError, Retrieval, SearchPagination, SourceDocument, SourceFile,
    BASE_SQL, SAG_STATS_SQL,
};
pub use sag2_core::{
    AnalysisError, ChunkError, ChunkProfile, DictionaryAnalysis, Language, Profile, QueryMode,
    DEFAULT_CHUNK_CHARS, MIN_CHUNK_CHARS,
};
pub use signature::{
    changed_field, chunk_policy, chunk_profile_from_signature, signature, signature_with,
    CHUNK_POLICY, INDEX_SCHEMA,
};
pub use statistics::{Statistics, StatisticsError};
impl std::fmt::Debug for CorpusIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CorpusIndex")
            .field("path", &self.path)
            .field("signature", &self.signature)
            .field("total", &self.statistics.total)
            .finish_non_exhaustive()
    }
}

/// A SQLite failure behind an opaque wrapper.
///
/// `rusqlite` stays an implementation detail of this crate: the error types
/// that cross the crate boundary carry this wrapper, so a downstream library
/// never has to name a `rusqlite` type to match on a failure.  The message and
/// [`std::error::Error::source`] chain are preserved.
#[derive(Debug)]
pub struct SqliteError(rusqlite::Error);

impl SqliteError {
    /// The SQLite error code, when the failure carries one.
    pub fn code(&self) -> Option<i32> {
        match &self.0 {
            rusqlite::Error::SqliteFailure(error, _) => Some(error.code as i32),
            _ => None,
        }
    }
}

impl std::fmt::Display for SqliteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl std::error::Error for SqliteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl From<rusqlite::Error> for SqliteError {
    fn from(error: rusqlite::Error) -> Self {
        SqliteError(error)
    }
}

/// The SQLite version compiled into this build (`rusqlite`'s bundled
/// amalgamation).  Gate A records it so a mismatch with the golden is visible.
pub fn sqlite_version() -> &'static str {
    rusqlite::version()
}

/// The tokeniser memo capacity (`sag2.py:69` `lru_cache(maxsize=8192)`).
const TOKEN_CACHE_ENTRIES: usize = 8192;

/// The byte budget of the tokeniser memo (the reference's
/// `TOKEN_CACHE_MAX_BYTES`, `text.rs:31`).
const TOKEN_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Inputs longer than this many UTF-8 bytes bypass the memo (the reference's
/// `TOKEN_CACHE_MAX_INPUT_BYTES`, `text.rs:32`): a multi-megabyte query is
/// tokenised once per call instead of being copied into the cache key and
/// retained until the entry cap evicts it.
const TOKEN_CACHE_MAX_INPUT_BYTES: usize = 8192;

/// One memo key: the index's analysis identity plus the input text.
///
/// The identity is the analysis profile id and dictionary fingerprint the index
/// was opened with, so two indexes over different pipelines never share a
/// vector even if they shared one process.
#[derive(Clone, Hash, PartialEq, Eq)]
struct TokenCacheKey {
    identity: Arc<str>,
    text: String,
}

/// The reference's per-entry accounting (`text.rs:39-41`): the source text,
/// the `Vec<String>`'s inline headers and each token's own bytes.
fn entry_bytes(key: &TokenCacheKey, tokens: &[String]) -> usize {
    key.text.len() + std::mem::size_of_val(tokens) + tokens.iter().map(String::len).sum::<usize>()
}

/// A memo over the query-side tokeniser, bounded by entry count and bytes.
///
/// The token vector is a pure function of `(profile, dictionary, text)`, so a
/// hit is bit-identical to an uncached call; eviction is FIFO because the cache
/// only affects how often the pipeline runs, never what it returns.  Inputs
/// above [`TOKEN_CACHE_MAX_INPUT_BYTES`] are never inserted, and the total
/// entry bytes stay within the budget.
struct TokenCache {
    capacity: usize,
    max_bytes: usize,
    bytes: usize,
    entries: HashMap<TokenCacheKey, Arc<Vec<String>>>,
    order: VecDeque<TokenCacheKey>,
}

impl TokenCache {
    fn new(capacity: usize) -> Self {
        TokenCache::with_limits(capacity, TOKEN_CACHE_MAX_BYTES)
    }

    fn with_limits(capacity: usize, max_bytes: usize) -> Self {
        TokenCache {
            capacity,
            max_bytes,
            bytes: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&self, key: &TokenCacheKey) -> Option<Arc<Vec<String>>> {
        self.entries.get(key).map(Arc::clone)
    }

    fn put(&mut self, key: TokenCacheKey, tokens: Arc<Vec<String>>) {
        if self.capacity == 0 || self.entries.contains_key(&key) {
            return;
        }
        let bytes = entry_bytes(&key, &tokens);
        // A single entry larger than the whole budget would evict everything
        // and then still be over it, so it is not retained at all.
        if bytes > self.max_bytes {
            return;
        }
        self.bytes += bytes;
        self.entries.insert(key.clone(), tokens);
        self.order.push_back(key);
        while self.entries.len() > self.capacity || self.bytes > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(tokens) = self.entries.remove(&oldest) {
                self.bytes -= entry_bytes(&oldest, &tokens);
            }
        }
    }
}

/// One opened index: statistics, a read-only connection pool, the signature it
/// was validated against and the analysis profile it was built with
/// (`sag2.py:174-206` `CorpusIndex`).
pub struct CorpusIndex {
    path: PathBuf,
    signature: String,
    profile: Profile,
    /// The source tree this handle materialises chunk text from, or `None` for
    /// a materialised index.  Cleared at open for a materialised index, so it
    /// reports the *effective* mode, not the caller's request.
    source_dir: Option<PathBuf>,
    /// The dictionary the profile segments with, opened once by
    /// [`CorpusIndex::open`].  Every query-side tokenisation uses it, so the
    /// query stream and the stored stream come from one dictionary.
    dictionary: Option<Arc<DictionaryAnalysis>>,
    /// The corpus statistics this index serves and the pool re-checks against
    /// the file (`IndexIdentity` holds the same `Arc`).
    statistics: Arc<Statistics>,
    pool: pool::QueryPool,
    /// `self.frequencies`, the mutable frequency memo (`sag2.py:551-583`).
    frequencies: Mutex<BTreeMap<String, i64>>,
    /// The analysis identity every [`TokenCacheKey`] carries.
    token_identity: Arc<str>,
    /// The query-side tokeniser memo (`sag2.py:69`), shared by every thread
    /// that queries this index.
    token_cache: Mutex<TokenCache>,
    /// `self.name_pattern`, compiled on first use from the corpus aliases.
    name_pattern: OnceLock<Option<expand::NamePattern>>,
    /// The resolved path/exclude scopes this handle has seen (`S4-5`).
    scope_cache: Mutex<scope::ScopeCache>,
}

impl CorpusIndex {
    pub(crate) fn new(
        path: PathBuf,
        signature: String,
        profile: Profile,
        source_dir: Option<PathBuf>,
        dictionary: Option<Arc<DictionaryAnalysis>>,
        statistics: Arc<Statistics>,
        pool: pool::QueryPool,
    ) -> Self {
        let frequencies = statistics.frequencies.clone();
        let token_identity: Arc<str> =
            match dictionary.as_deref().map(DictionaryAnalysis::fingerprint) {
                Some(fingerprint) => format!("{profile}|{fingerprint}").into(),
                None => format!("{profile}|").into(),
            };
        CorpusIndex {
            path,
            signature,
            profile,
            source_dir,
            dictionary,
            statistics,
            pool,
            frequencies: Mutex::new(frequencies),
            token_identity,
            token_cache: Mutex::new(TokenCache::new(TOKEN_CACHE_ENTRIES)),
            name_pattern: OnceLock::new(),
            scope_cache: Mutex::new(scope::ScopeCache::with_default_capacity()),
        }
    }

    /// The file this index reads.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The validated `metadata.signature`.
    pub fn signature(&self) -> &str {
        &self.signature
    }

    /// The corpus sha256 the validated signature certifies.
    ///
    /// The signature's first field is the fingerprint of the corpus bytes the
    /// index was built from (`sag2.py:211-220`).  An index that opened always
    /// has one, because [`open`] rejects a signature that is not the expected
    /// array; a hand-built [`CorpusIndex`] with another string returns `None`.
    pub fn corpus_fingerprint(&self) -> Option<String> {
        crate::signature::fingerprint(&self.signature)
    }

    /// The source tree this handle materialises chunk text from, or `None` for
    /// a materialised index.
    ///
    /// This is the **effective** mode: a materialised index clears the value at
    /// open, so a caller that passed a tree to it sees `None` here and gets
    /// exactly the rows it would get without one.
    ///
    /// A contentless index's value is the tree resolved **once at open**
    /// (`signature::resolve`, matching the reference's `source_dir.resolve()` in
    /// `sag2.py:210`): absolute, and symlink-free when the path exists.  It is
    /// therefore not necessarily the spelling the caller passed — comparing it
    /// with a relative or symlinked argument will not be equal.
    pub fn source_dir(&self) -> Option<&Path> {
        self.source_dir.as_deref()
    }

    /// The analysis profile this index was built and opened with
    /// (`rust_index_metadata.analysis`).
    ///
    /// Query-side tokenisation uses it, so the query stream and the stored
    /// stream always come from the same pipeline.
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// `rust_index_metadata.analysis_dict`: the dictionary fingerprint this
    /// index was built with, or `None` for the dictionary-free profiles.
    ///
    /// A profile that needs a dictionary cannot be opened without one, so this
    /// is `Some` exactly for a Japanese index.
    pub fn dictionary_fingerprint(&self) -> Option<&str> {
        self.dictionary
            .as_deref()
            .map(DictionaryAnalysis::fingerprint)
    }

    /// Tokenise `text` with this index's own pipeline, memoised per index.
    ///
    /// This is the only query-side tokenisation entry point: it uses the
    /// dictionary opened for the index, so name repair, query construction and
    /// `expansion_terms` cannot drift from the stored token stream.  The only
    /// failure is the dictionary itself; a cached hit returns the same vector
    /// the pipeline produced and allocates nothing beyond the key.
    pub(crate) fn tokenize(&self, text: &str) -> Result<Arc<Vec<String>>, AnalysisError> {
        // The reference's large-input bypass (`text.rs:59`): tokenising from
        // the bytes avoids copying the input into a cache key it would never
        // be evicted from under the entry cap alone.
        if text.len() > TOKEN_CACHE_MAX_INPUT_BYTES {
            return Ok(Arc::new(sag2_core::tokenize_with_segmenter(
                self.profile,
                text,
                self.dictionary.as_deref(),
            )?));
        }
        let key = TokenCacheKey {
            identity: Arc::clone(&self.token_identity),
            text: text.to_owned(),
        };
        if let Some(cached) = self
            .token_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
        {
            return Ok(cached);
        }
        let tokens = Arc::new(sag2_core::tokenize_with_segmenter(
            self.profile,
            text,
            self.dictionary.as_deref(),
        )?);
        self.token_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .put(key, Arc::clone(&tokens));
        Ok(tokens)
    }

    /// `tokenize(text)` with this index's own pipeline (`sag2.py:88`).
    ///
    /// The query-side token stream is an observable of the reference contract:
    /// `match_query` builds its expression from it and `expansion_terms` uses
    /// it for its "already in the query" filter.  The vector is copied out of
    /// the memo, so a caller cannot mutate the cached tokens.
    pub fn query_terms(&self, text: &str) -> Result<Vec<String>, AnalysisError> {
        Ok(self.tokenize(text)?.as_ref().clone())
    }

    /// Corpus statistics loaded from `index_statistics` at open.
    ///
    /// These are the handle's open-time facts, not a live view: a rebuild of
    /// another corpus behind this path does not replace them, and this accessor
    /// keeps returning corpus A's numbers after such a rebuild.  It reads no
    /// row and consults no guard, so it is not refused either.  Every read that
    /// *scores* with these values (`retrieve`, `retrieve_rows`,
    /// `materialize`) and every derived memo (the frequency map, the alias
    /// pattern) is refused with [`QueryError::IndexReplaced`] once the file no
    /// longer matches them; reopen the path to adopt a rebuilt file.
    pub fn statistics(&self) -> &Statistics {
        &self.statistics
    }

    /// The number of read-only connections this index's query pool opens
    /// (`QueryOptions::workers` when it was opened).
    ///
    /// This is the natural backpressure limit for concurrent retrieval: more
    /// in-flight queries than connections only queue on the pool's mutexes.  It
    /// answers before the pool is warm, so a caller that shapes its own fan-out
    /// does not depend on the lazy open.
    pub fn query_workers(&self) -> usize {
        self.pool.workers()
    }

    /// Open this index's query connections.
    ///
    /// [`open_readonly`] and [`open_recorded`] call this before returning, so
    /// an index opened for reading through either is queryable.
    /// [`CorpusIndex::open`] and the decision-table `open()` do not: a build
    /// never queries, and `open()`'s only successful outcome is
    /// [`Decision::Reuse`], which returns the index with the pool still cold.
    /// The pool opens on first use if such a caller does query — a failure
    /// then surfaces as [`QueryError::Pool`].  It stays public for a caller
    /// that builds an index and then serves it from several threads: warming
    /// there is where the open failure ([`OpenError::RankExtension`],
    /// [`OpenError::Sqlite`], the write-ahead-log refusals
    /// [`OpenError::WalBeside`] and [`OpenError::WalMode`], or
    /// [`OpenError::IndexReplaced`]) can be surfaced on the caller's own thread
    /// before the index is shared.
    pub fn warm(&self) -> Result<(), OpenError> {
        self.pool.warm()
    }

    /// Whether the reader pool has been opened (`#[cfg(test)]`).
    #[cfg(test)]
    pub(crate) fn pool_is_warm(&self) -> bool {
        self.pool.is_warm()
    }

    /// `CorpusIndex.retrieve` (`sag2.py:454-464`).
    ///
    /// `excluded` is a set, so it is always ascending and de-duplicated before
    /// it reaches SQLite as a single `json_each(?)` parameter (design §13.5).
    pub fn retrieve(
        &self,
        expression: &str,
        excluded: &BTreeSet<i64>,
        limit: usize,
        term: Option<&str>,
    ) -> Result<Vec<Hit>, QueryError> {
        self.retrieve_scoped(expression, excluded, limit, term, None)
    }

    /// [`retrieve`](Self::retrieve) restricted to `scope` document ids.
    ///
    /// `scope = None` is exactly [`retrieve`](Self::retrieve): the same
    /// `BASE_SQL` text and the same rows.  A scope filters the candidate set
    /// before `ORDER BY score,rowid LIMIT`, so a scoped hit carries exactly the
    /// score it has unscoped — `sag_stats` still runs on the base expression
    /// over the whole corpus (`S4-5`).  The ids are sorted and de-duplicated
    /// once here, so argument order cannot change the cache key.  An empty
    /// slice is a real scope that selects nothing.
    pub fn retrieve_scoped(
        &self,
        expression: &str,
        excluded: &BTreeSet<i64>,
        limit: usize,
        term: Option<&str>,
        scope: Option<&[i64]>,
    ) -> Result<Vec<Hit>, QueryError> {
        let request = RankRequest::new(expression, excluded, limit);
        let request = match scope {
            Some(ids) => request.with_scope(ids),
            None => request,
        };
        self.pool.retrieve(&request, term)
    }

    /// [`retrieve`](Self::retrieve) plus the hop-0 pruning branch's decision
    /// (`sag2.py:500-520`).
    ///
    /// The branch only runs for an unrestricted retrieval (`term = None`) with
    /// `limit >= 100`, at least eight quoted phrases and one IDF per phrase;
    /// a per-term retrieval never reaches it, which is why this entry point
    /// takes no `term`.  The rows are exactly what `retrieve` returns for the
    /// same expression, excluded set, limit and `term = None`.
    pub fn retrieve_with_decision(
        &self,
        expression: &str,
        excluded: &BTreeSet<i64>,
        limit: usize,
    ) -> Result<Retrieval, QueryError> {
        let request = RankRequest::new(expression, excluded, limit);
        self.pool.retrieve_with_decision(&request)
    }

    /// One page of a per-file ranking: the best chunk of each document.
    ///
    /// This is the product shape a file list needs (`W/core/src/store.rs:2645`):
    /// the expression is scored once over the whole match set, the rows are
    /// partitioned by `document_id` and reduced to the best chunk by
    /// `(score, id)`, and that list is ordered by `(score, id)` and paged.  A
    /// page row's `score` is its document's best chunk's raw `sag_bm25` value
    /// with the base statistics blob — no per-document aggregation — so the
    /// scores are the same numbers the chunk ranking produces and ties keep
    /// ascending chunk id order.
    ///
    /// [`SearchPagination::total`] counts the distinct documents that match the
    /// expression (independently of the page), and `page` is clamped to
    /// `1..=ceil(total / page_size)`; `page_size` is clamped to at least one.
    /// An empty expression has no rows (`total = 0`, `page = 1`) without
    /// reaching SQLite, which rejects an empty FTS5 expression.
    ///
    /// `scope` restricts the matching documents before the window runs, so
    /// `total` is the distinct count *in scope*; `None` is the whole corpus.
    ///
    /// # Stale sources
    ///
    /// The bodies come from the same materialiser as
    /// [`retrieve`](Self::retrieve), but only the rows on the returned page are
    /// materialised.  In contentless mode, a source file behind one of those
    /// rows that is missing, unreadable or no longer hashes to
    /// `source_files.sha256` fails the call with the typed
    /// [`QueryError::SourceIo`], [`QueryError::SourcePath`] or
    /// [`QueryError::SourceChanged`] rather than silently dropping the row.  A
    /// stale document that is not on the returned page is not evaluated and
    /// does not fail the call.  `total` always counts the index's documents,
    /// independently of which page (if any) is materialised.
    pub fn search_files_page(
        &self,
        expression: &str,
        excluded: &BTreeSet<i64>,
        page: usize,
        page_size: usize,
        scope: Option<&[i64]>,
    ) -> Result<(Vec<Hit>, SearchPagination), QueryError> {
        if expression.is_empty() {
            return Ok((
                Vec::new(),
                SearchPagination {
                    total: 0,
                    page: 1,
                    page_size: page_size.max(1),
                },
            ));
        }
        let excluded: Arc<[i64]> = excluded.iter().copied().collect::<Vec<i64>>().into();
        let excluded_json = id_set_json(excluded.as_ref());
        let scope_json = scope.map(|ids| scope::canonical(ids).1);
        self.pool.search_files_page(
            expression,
            &excluded_json,
            page,
            page_size,
            scope_json.as_deref(),
        )
    }

    /// Resolve `--path` and `--exclude` values to `document_id`s once per
    /// handle.
    ///
    /// A `path` is a file (`a/b.md`) or a directory prefix (`a`, matching every
    /// stored path at or below it); an `exclude` is a glob over the stored path
    /// (`*` and `?` do not cross `/`, `**` does).  Both are matched against
    /// `source_files.path`, the only path map the index stores, so this only
    /// works for a contentless (`source_dir`) index: a materialised one stores
    /// no path and answers [`QueryError::ScopeUnsupported`].
    ///
    /// `None` means "no filter": nothing was asked for, or the selection covers
    /// every stored document and the predicate would be a no-op.  `Some(ids)`
    /// is ascending and de-duplicated, and an empty slice is a real scope that
    /// matches nothing (the query then returns zero hits, not an error).  The
    /// resolution is cached per canonical request (16 entries, FIFO), so a
    /// caller may resolve the same scope for every request without re-reading
    /// the path map.
    pub fn resolve_scope(
        &self,
        paths: &[String],
        excludes: &[String],
    ) -> Result<Option<Arc<[i64]>>, QueryError> {
        if paths.is_empty() && excludes.is_empty() {
            return Ok(None);
        }
        let key = scope::ScopeKey::new(paths, excludes, self.source_dir.as_deref());
        {
            let cache = self
                .scope_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(cached) = cache.get(&key) {
                return Ok(cached);
            }
        }
        let patterns = scope::patterns(key.excludes())?;
        let rows = self.pool.session()?.source_files()?;
        let resolved = scope::resolve(key.paths(), &patterns, &rows, self.source_dir.as_deref());
        self.scope_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .put(key, resolved.clone());
        Ok(resolved)
    }

    /// Read one document's source body through the stored, sha256-verified
    /// path (`S7-4`).
    ///
    /// A citation needs the passage text *and* the identity of the file it came
    /// from; this returns the stored relative [`SourceDocument::path`], the
    /// `source_files.sha256` as [`SourceDocument::version`], and the whole file
    /// as [`SourceDocument::content`].  The read is the same one the query
    /// materialiser performs: a file missing since the build is
    /// [`QueryError::SourceIo`], one whose bytes moved is
    /// [`QueryError::SourceChanged`], a stored path that escapes the tree is
    /// [`QueryError::SourcePath`], and a non-UTF-8 file is
    /// [`QueryError::SourceNotUtf8`] — never a lossy or partial body.
    ///
    /// Only a contentless (`source_dir`) index has a source path map; a
    /// materialised index answers [`QueryError::SourceMissing`] because there is
    /// no file to read.
    pub fn source_document(&self, document_id: i64) -> Result<SourceDocument, QueryError> {
        let Some(source_dir) = self.source_dir.as_deref() else {
            return Err(QueryError::SourceMissing { document_id });
        };
        self.pool
            .session()?
            .source_document(source_dir, document_id)
    }

    /// The `source_files` identity of one document: `(path, sha256)`.
    ///
    /// The stored relative path and the digest of the file's bytes at build
    /// time, read from `source_files` without opening the source tree — the
    /// citation identity of [`source_document`](Self::source_document) minus
    /// the body read.  `None` when the index stores no path map: a materialised
    /// build has no `source_files` table.  On a contentless index a document
    /// without a row is [`QueryError::SourceMissing`].
    pub fn source_identity(
        &self,
        document_id: i64,
    ) -> Result<Option<(String, String)>, QueryError> {
        self.pool.session()?.source_identity(document_id)
    }

    /// Every document's stored `(document_id, path, sha256)` identity, in
    /// stable `path` order (`S7-5`).
    ///
    /// This is the file set a `read`/`grep`/`list` tool may surface: the
    /// enumeration comes from `source_files`, so a file the index does not
    /// contain can never be returned.  A materialised index stores no path map
    /// and answers [`QueryError::ScopeUnsupported`].
    pub fn source_files(&self) -> Result<Vec<SourceFile>, QueryError> {
        self.pool.session()?.indexed_files()
    }

    /// The stored identities selected by `paths`, preserving [`source_files`]'s
    /// order (`S7-5`).
    ///
    /// Each entry is a file or a directory prefix, with the same rules
    /// [`resolve_scope`](Self::resolve_scope) documents.  An empty `paths` (or
    /// a value that selects every document) is every stored file, not `None`:
    /// a tool that must name the exact file it read cannot treat "covers all"
    /// as "no answer".  A path that matches no stored file yields an empty
    /// list, which the caller turns into its own refusal.
    pub fn source_files_matching(&self, paths: &[String]) -> Result<Vec<SourceFile>, QueryError> {
        let files = self.source_files()?;
        if paths.is_empty() {
            return Ok(files);
        }
        let key = scope::ScopeKey::new(paths, &[], self.source_dir.as_deref());
        Ok(files
            .into_iter()
            .filter(|file| {
                let stored = file.path.replace('\\', "/");
                key.paths()
                    .iter()
                    .any(|scope| scope::path_matches(&stored, scope, self.source_dir.as_deref()))
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        open_recorded, CorpusIndex, Document, DocumentIdx, IndexOptions, Profile, QueryOptions,
        RebuildPolicy, TokenCache, TokenCacheKey, TOKEN_CACHE_MAX_INPUT_BYTES,
    };

    #[test]
    fn build_leaves_the_pool_cold() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [
            Document {
                title: "Anchor",
                text: "the anchor document",
                path: None,
                idx: DocumentIdx::Absent,
            },
            Document {
                title: "Birthplace",
                text: "a birthplace of things",
                path: None,
                idx: DocumentIdx::Absent,
            },
        ];
        let (built, _) = CorpusIndex::open(
            &path,
            &corpus,
            "fixture",
            IndexOptions {
                profile: Profile::Sag2ZhV1,
                rebuild: RebuildPolicy::Always,
                ..IndexOptions::default()
            },
        )
        .expect("build the fixture index");
        assert!(!built.pool_is_warm(), "a build never queries");

        let reopened = open_recorded(&path, None, QueryOptions::default()).expect("reopen");
        assert!(reopened.pool_is_warm(), "a read-only open warms the pool");
    }

    /// `inspect` waits for a concurrent writer's commit lock instead of
    /// reading a valid, unchanged index as an immediate `SQLITE_BUSY`.
    ///
    /// A second connection holds `EXCLUSIVE` for 400 ms; `inspect`'s first
    /// `sqlite_master` read blocks on it, then succeeds.  Without the busy
    /// timeout the search's generation pin would collapse that lock into
    /// `SearchError::IndexChanged` before any query ran.
    #[test]
    fn an_inspected_index_waits_for_the_write_lock() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "Anchor",
            text: "the anchor document with words",
            path: None,
            idx: DocumentIdx::Absent,
        }];
        let (built, _) = CorpusIndex::open(
            &path,
            &corpus,
            "fixture",
            IndexOptions {
                profile: Profile::Sag2ZhV1,
                rebuild: RebuildPolicy::Always,
                ..IndexOptions::default()
            },
        )
        .expect("build the fixture index");
        drop(built);

        let (ready_sender, ready) = std::sync::mpsc::channel();
        let locked = path.clone();
        let holder = std::thread::spawn(move || {
            let db = rusqlite::Connection::open(&locked).expect("holder opens");
            db.busy_timeout(Duration::from_secs(5))
                .expect("holder timeout");
            db.execute_batch("BEGIN EXCLUSIVE").expect("holder locks");
            ready_sender.send(()).expect("holder ready");
            std::thread::sleep(Duration::from_millis(400));
            db.execute_batch("COMMIT").expect("holder commits");
        });
        ready.recv().expect("the holder acquired the lock");

        let started = std::time::Instant::now();
        let existing = crate::inspect(&path)
            .expect("a contended inspect waits for the lock instead of failing with SQLITE_BUSY");
        let waited = started.elapsed();
        holder.join().expect("holder thread");
        assert!(existing.file_exists, "the fixture index is on disk");
        assert!(
            existing.signature.is_some(),
            "the fixture records a signature"
        );
        assert!(
            waited >= Duration::from_millis(100),
            "inspect returned in {waited:?} and never waited for the lock"
        );
    }

    #[test]
    fn token_cache_evicts_on_bytes_and_skips_oversized_entries() {
        let key = |text: &str| TokenCacheKey {
            identity: std::sync::Arc::from("identity"),
            text: text.to_owned(),
        };
        // Each entry is `1 (key text) + size_of::<String>() (inline header) +
        // 24 (token)`.
        let entry = 1 + std::mem::size_of::<String>() + 24;
        let mut cache = TokenCache::with_limits(8, 3 * entry - 1);
        cache.put(key("a"), std::sync::Arc::new(vec!["x".repeat(24)]));
        cache.put(key("b"), std::sync::Arc::new(vec!["y".repeat(24)]));
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.bytes, 2 * entry);

        // The third entry takes the total over the budget, so the oldest goes.
        cache.put(key("c"), std::sync::Arc::new(vec!["z".repeat(24)]));
        assert_eq!(cache.entries.len(), 2);
        assert_eq!(cache.bytes, 2 * entry);
        assert!(!cache.entries.contains_key(&key("a")));

        // A single entry above the whole budget is not retained.
        cache.put(key("d"), std::sync::Arc::new(vec!["w".repeat(3 * entry)]));
        assert!(!cache.entries.contains_key(&key("d")));
        assert_eq!(cache.entries.len(), 2);
    }

    #[test]
    fn token_cache_bypasses_inputs_above_the_limit() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "Anchor",
            text: "the anchor document with words",
            path: None,
            idx: DocumentIdx::Absent,
        }];
        let (index, _) = CorpusIndex::open(
            &path,
            &corpus,
            "fixture",
            IndexOptions {
                profile: Profile::Sag2ZhV1,
                rebuild: RebuildPolicy::Always,
                ..IndexOptions::default()
            },
        )
        .expect("build the fixture index");

        index
            .query_terms("anchor words")
            .expect("tokenise a cacheable input");
        assert_eq!(index.token_cache.lock().unwrap().entries.len(), 1);

        let large = "anchor ".repeat(TOKEN_CACHE_MAX_INPUT_BYTES / "anchor ".len() + 1);
        assert!(large.len() > TOKEN_CACHE_MAX_INPUT_BYTES);
        let first = index.query_terms(&large).expect("tokenise the large input");
        let second = index
            .query_terms(&large)
            .expect("tokenise the large input again");
        assert_eq!(first, second, "the bypass must not change the token stream");
        assert!(!first.is_empty());
        assert_eq!(
            index.token_cache.lock().unwrap().entries.len(),
            1,
            "an input above the bypass limit must not be retained"
        );
    }
}
