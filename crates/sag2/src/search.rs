//! `search_sag2` (`sag2.py:930-1043`).
//!
//! The loop is ported verbatim; every ordering decision is load-bearing:
//!
//! * `ranked()` sorts by `(-jev_score, -fusion_score, id)`; `fusion_score` is
//!   `1 / (61 + i)` over the retrieval order.
//! * `protected` (hop 0's first five) and `carried` (the previous frontier)
//!   keep Python's dict-update order, which decides the pool order and thus
//!   the `candidate_{id}` insertion order inside a payload.
//! * The hop-2 pool splits into surviving history and at most 20 incoming
//!   candidates, and its evidence is the previous top ten with
//!   `previous_jev_score` attached - the one branch that reaches
//!   `evidence_score_note` and the `Multiple`/`Bridge` oracle scores.
//! * The final head is `rank_dpp(final[:10])` followed by `final[10:]`.
//!
//! `max_hops = 0` still scores once (`sag2.py:1007`); see design §8.4.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crate::judge::{BatchDetail, Judge, JudgeError, RoundUsage};
use crate::{
    rank_dpp, CorpusIndex, DppError, ExpansionError, ExpansionQuery, ExpansionTerm, Hit,
    QueryError, QueryMode, Seed, Usage, UsageBatch,
};

/// One candidate: the retrieved chunk plus what the search loop adds.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// The retrieved chunk and its BM25 score.
    pub hit: Hit,
    /// The expansion round that produced or last re-scored it (0..=2).
    pub hop: u32,
    /// `1 / (61 + i)` over the retrieval order.
    pub fusion_score: f64,
    /// The judge's `noul` score; `0.0` until a round scores the candidate.
    pub jev_score: f64,
    /// The model that returned `jev_score`, when a judge set one.
    pub jev_model: Option<String>,
    /// Set only on hop 2's evidence (`sag2.py:1011`).
    pub previous_jev_score: Option<f64>,
}

/// A cancellation flag shared with the running [`search`].
///
/// Cloning a token shares the flag, so the caller keeps one handle and hands a
/// clone to [`SearchOptions::cancel`].  Another thread, or the judge itself,
/// trips it with [`cancel`](Self::cancel); `search` reads it between hops and
/// before it returns, and a tripped token ends the run with
/// [`SearchError::Cancelled`] instead of a partial result.
#[derive(Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    /// A token that is not cancelled.
    pub fn new() -> Self {
        Self::default()
    }

    /// Trip the token; every later [`is_cancelled`](Self::is_cancelled) reads
    /// `true`.  Calling it more than once is a no-op.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Whether [`cancel`](Self::cancel) has been called.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

impl std::fmt::Debug for CancelToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl PartialEq for CancelToken {
    /// Two tokens are equal only when they share one flag; the current state
    /// is not part of the request, so a trip does not change option equality.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cancelled, &other.cancelled)
    }
}

/// How [`search`] orders the final candidate list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FinalRanking {
    /// Reorder the first ten by [`rank_dpp`] (`sag2.py:1034-1043`), the
    /// reference's behaviour and the default.
    #[default]
    Dpp,
    /// Keep the judge's order (`ranked(retained)`), truncated to
    /// `candidate_k`, with no DPP reordering (`S5-6`).
    ///
    /// The near-duplicate demotion and the quadratic kernel are gone; the
    /// order is exactly the last judge round's `ranked` order, and a run is no
    /// longer sensitive to the DPP's float tie-breaks.
    Relevance,
}

/// `sag2.py:935-940`.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchOptions {
    /// Retrieved candidates per round and in the final result
    /// ([`crate::DEFAULT_CANDIDATE_K`]).
    pub candidate_k: usize,
    /// Frontier seeds carried into the next hop ([`crate::DEFAULT_SEED_K`]).
    pub seed_k: usize,
    /// Expansion rounds; `0..=2`, anything else is [`SearchError::Hops`]
    /// ([`crate::DEFAULT_MAX_HOPS`]).
    pub max_hops: u8,
    /// Expansion terms requested per hop
    /// ([`crate::DEFAULT_EXPANSION_TERM_LIMIT`]).
    pub expansion_term_limit: usize,
    /// `context` (`sag2.py:939`): `Some` turns on the history branches of the
    /// judge state.
    pub context: Option<SearchContext>,
    /// How the query becomes the hop-0 FTS5 expression ([`QueryMode`]).
    ///
    /// [`QueryMode::Lexical`] is the default and the only mode any gate
    /// replays; [`QueryMode::Phrase3`] is opt-in and nothing derives it from
    /// the index profile - a caller that wants phrase recall asks for it here.
    /// The mode is query-side only: the index is never touched, so switching
    /// it needs no rebuild.
    pub query_mode: QueryMode,
    /// Restrict every retrieval hop to these `document_id`s (`None` searches
    /// the whole corpus).
    ///
    /// The ids usually come from [`CorpusIndex::resolve_scope`], which maps
    /// paths and globs onto `source_files` once.  The scope filters
    /// the candidate set before the ranking's `LIMIT`, so a scoped hit carries
    /// exactly its unscoped score and the corpus-wide statistics are unchanged;
    /// expansion hops keep the same scope.  An empty list matches nothing.
    pub scope: Option<Arc<[i64]>>,
    /// How the final candidate list is ordered ([`FinalRanking::Dpp`] by
    /// default, which is the reference's behaviour).
    pub final_ranking: FinalRanking,
    /// An optional cancellation flag; `None` runs to the end.
    ///
    /// The check runs between hops and before the result is returned, so a
    /// cancelled run reports [`SearchError::Cancelled`] instead of the rounds
    /// that did finish.  Without a token the output is byte-identical to the
    /// reference's.
    pub cancel: Option<CancelToken>,
}

impl SearchOptions {
    /// The interactive product preset (W's defaults, `S5-5`).
    ///
    /// A cheaper loop than the reference default: at most two judge rounds
    /// (hops 0 and 1), 50 retrieved candidates per round and the same 10 seeds
    /// and 20 expansion terms.  The result limit W calls `top_k` is not an
    /// option here — the caller shapes [`SearchResult`] with
    /// [`SearchResult::top`] or [`SearchResult::distinct_files`] — and
    /// [`Default`] keeps the reference's values unchanged.
    pub fn product() -> Self {
        SearchOptions {
            candidate_k: 50,
            max_hops: 1,
            ..SearchOptions::default()
        }
    }
}

impl Default for SearchOptions {
    fn default() -> Self {
        SearchOptions {
            candidate_k: crate::DEFAULT_CANDIDATE_K,
            seed_k: crate::DEFAULT_SEED_K,
            max_hops: crate::DEFAULT_MAX_HOPS,
            expansion_term_limit: crate::DEFAULT_EXPANSION_TERM_LIMIT,
            context: None,
            query_mode: QueryMode::Lexical,
            scope: None,
            final_ranking: FinalRanking::Dpp,
            cancel: None,
        }
    }
}

/// The multi-turn search context (`sag2.py:831-846`).
#[derive(Debug, Clone, PartialEq)]
pub struct SearchContext {
    /// The question all earlier turns answered.
    pub original_question: String,
    /// `context["evidence"]`, merged with the current round's evidence.
    pub evidence: Vec<Candidate>,
    /// `context["search_history"]`, carried verbatim into the judge state.
    pub search_history: Vec<crate::Value>,
    /// `context["previous_decisions"]`, carried verbatim into the judge state.
    pub previous_decisions: crate::Value,
}

/// One `bm25`/`expansion` trace record (`sag2.py:969-980`).
#[derive(Debug, Clone, PartialEq)]
pub struct RetrievalTrace {
    /// `"bm25"` for hop 0, `"expansion"` afterwards.
    pub stage: &'static str,
    /// The expansion round this record belongs to.
    pub hop: u32,
    /// Number of candidates retrieved.
    pub count: usize,
    /// `document_id` of every candidate, in retrieval order.
    pub candidate_document_ids: Vec<i64>,
    /// Chunk id of every candidate, in retrieval order.
    pub candidate_ids: Vec<i64>,
    /// The expansion terms used (`[]` at hop 0).
    pub terms: Vec<String>,
    /// The scored expansion terms, in the reference's order.
    pub term_scores: Vec<ExpansionTerm>,
    /// One record per per-term query (`[]` at hop 0).
    pub expansion_queries: Vec<ExpansionQuery>,
}

/// One `jev` trace record (`sag2.py:1014-1031`).
#[derive(Debug, Clone, PartialEq)]
pub struct JudgeTrace {
    /// The round this record belongs to.
    pub hop: u32,
    /// Number of candidates the judge scored.
    pub count: usize,
    /// Candidates carried in from the previous frontier.
    pub carried_seed_count: usize,
    /// Hop-0 candidates protected from pruning (the first five).
    pub protected_bm25_count: usize,
    /// Evidence chunk ids passed with the round.
    pub evidence_ids: Vec<i64>,
    /// `ranked()` at the moment the round finished.
    pub scores: Vec<TraceScore>,
    /// The round's batches, without the hop tag.
    pub batches: Vec<BatchDetail>,
}

/// One `scores` entry of a [`JudgeTrace`].
#[derive(Debug, Clone, PartialEq)]
pub struct TraceScore {
    /// The chunk id.
    pub id: i64,
    /// The judge's `noul` score for it.
    pub score: f64,
}

/// A trace record, in emission order.
#[derive(Debug, Clone, PartialEq)]
pub enum TraceEntry {
    /// A `bm25` or `expansion` retrieval record.
    Retrieval(RetrievalTrace),
    /// A `jev` scoring record.
    Judge(JudgeTrace),
}

/// `search_sag2`'s return value (`sag2.py:1036-1043`).
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    /// Already DPP-reordered for the first ten.
    pub candidates: Vec<Candidate>,
    /// Hop 0's BM25 order before any judge touched it (`baseline_ids`).
    pub baseline: Vec<Candidate>,
    /// Every retrieval and judge record, in emission order.
    pub trace: Vec<TraceEntry>,
    /// Aggregated judge accounting.
    pub usage: Usage,
    /// Wall-clock duration; excluded from the gate comparison.
    pub elapsed_ms: u64,
    /// Always `"SAG2"`.
    pub algorithm: &'static str,
}

impl SearchResult {
    /// The first `limit` candidates, in result order.
    ///
    /// Truncation only: the order is the one [`search`] returned; a `limit`
    /// past the end returns the whole list and `0` returns an empty slice.
    pub fn top(&self, limit: usize) -> &[Candidate] {
        &self.candidates[..limit.min(self.candidates.len())]
    }

    /// At most `limit` candidates, one per document (`W`'s file view, `S5-5`).
    ///
    /// The first candidate seen for each `document_id` is kept, in
    /// [`candidates`](Self::candidates) order; later chunks of an already seen
    /// document are dropped without promoting anything.  `limit` counts
    /// documents, so a corpus with several passages per file returns one
    /// passage per file up to `limit` files, never reordering the result.
    pub fn distinct_files(&self, limit: usize) -> Vec<&Candidate> {
        let mut documents = BTreeSet::new();
        let mut distinct = Vec::new();
        for candidate in &self.candidates {
            if documents.len() >= limit {
                break;
            }
            if documents.insert(candidate.hit.document_id) {
                distinct.push(candidate);
            }
        }
        distinct
    }
}

/// A failure of the search loop.
#[derive(Debug)]
#[non_exhaustive]
pub enum SearchError {
    /// `sag2.py:941-942`.
    Hops(u8),
    /// The caller's [`SearchOptions::cancel`] token was tripped.
    ///
    /// Reported between hops or before the result is returned, never as a
    /// truncated result: the rounds that did finish are discarded.
    Cancelled,
    /// The index file behind the handle changed while the search was running.
    ///
    /// A hop's rows and its judge scores must come from one index generation;
    /// W re-checks its index version at every hop boundary and fails the same
    /// way ("索引已更新，请重新查询").  Run the search again on a handle opened
    /// after the rebuild.
    IndexChanged,
    /// `CorpusIndex::match_query` or a retrieval call failed.
    Query(QueryError),
    /// Whole-query expansion failed.
    Expansion(ExpansionError),
    /// The judge rejected the round.
    Judge(JudgeError),
    /// The final DPP reordering failed.
    Dpp(DppError),
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SearchError::Hops(hops) => {
                write!(
                    formatter,
                    "SAG2 supports at most two expansion rounds (got {hops})"
                )
            }
            SearchError::Cancelled => write!(formatter, "the search was cancelled"),
            SearchError::IndexChanged => write!(
                formatter,
                "the index changed while the search was running; run the search again"
            ),
            SearchError::Query(error) => write!(formatter, "{error}"),
            SearchError::Expansion(error) => write!(formatter, "{error}"),
            SearchError::Judge(error) => write!(formatter, "{error}"),
            SearchError::Dpp(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for SearchError {}

impl From<QueryError> for SearchError {
    fn from(error: QueryError) -> Self {
        SearchError::Query(error)
    }
}

impl From<sag2_index::ExpansionError> for SearchError {
    fn from(error: sag2_index::ExpansionError) -> Self {
        SearchError::Expansion(error)
    }
}

impl From<JudgeError> for SearchError {
    fn from(error: JudgeError) -> Self {
        SearchError::Judge(error)
    }
}

impl From<DppError> for SearchError {
    fn from(error: DppError) -> Self {
        SearchError::Dpp(error)
    }
}

/// A Python dict keyed by chunk id: insertion order plus replace-in-place
/// (a key keeps its first position when its value is replaced).
struct IdMap {
    entries: Vec<(i64, Candidate)>,
    positions: HashMap<i64, usize>,
}

impl IdMap {
    fn new() -> Self {
        IdMap {
            entries: Vec::new(),
            positions: HashMap::new(),
        }
    }

    fn from_candidates(candidates: impl IntoIterator<Item = Candidate>) -> Self {
        let mut map = IdMap::new();
        map.extend(candidates);
        map
    }

    fn insert(&mut self, candidate: Candidate) {
        let id = candidate.hit.id;
        match self.positions.get(&id) {
            Some(&position) => self.entries[position].1 = candidate,
            None => {
                self.positions.insert(id, self.entries.len());
                self.entries.push((id, candidate));
            }
        }
    }

    fn extend(&mut self, candidates: impl IntoIterator<Item = Candidate>) {
        for candidate in candidates {
            self.insert(candidate);
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn contains(&self, id: i64) -> bool {
        self.positions.contains_key(&id)
    }

    fn values(&self) -> impl Iterator<Item = &Candidate> {
        self.entries.iter().map(|(_, candidate)| candidate)
    }
}

/// `sorted(retained.values(), key=lambda c: (-c["jev_score"],
/// -c["fusion_score"], c["id"]))`.  `slice::sort_by` is stable, like
/// Python's `list.sort`.  Returns references so the caller clones only the
/// candidates it keeps.
fn ranked(retained: &IdMap) -> Vec<&Candidate> {
    let mut candidates: Vec<&Candidate> = retained.values().collect();
    candidates.sort_by(|left, right| {
        right
            .jev_score
            .partial_cmp(&left.jev_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                right
                    .fusion_score
                    .partial_cmp(&left.fusion_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| left.hit.id.cmp(&right.hit.id))
    });
    candidates
}

/// `{c["id"]: c for c in [*a, *b]}.values()`: `a`'s order, then `b`'s new ids,
/// with a duplicate keeping its first position and the later value.
fn merged<'a>(
    first: impl IntoIterator<Item = &'a Candidate>,
    second: impl IntoIterator<Item = &'a Candidate>,
) -> Vec<&'a Candidate> {
    let mut positions: HashMap<i64, usize> = HashMap::new();
    let mut merged: Vec<&Candidate> = Vec::new();
    for candidate in first.into_iter().chain(second) {
        match positions.get(&candidate.hit.id) {
            Some(&position) => merged[position] = candidate,
            None => {
                positions.insert(candidate.hit.id, merged.len());
                merged.push(candidate);
            }
        }
    }
    merged
}

/// The pool of a non-zero hop.
fn merged_pool(protected: &IdMap, carried: &IdMap, candidates: &[Candidate]) -> Vec<Candidate> {
    merged(
        protected.values(),
        carried.values().chain(candidates.iter()),
    )
    .into_iter()
    .cloned()
    .collect()
}

fn seeds(frontier: &[Candidate]) -> Vec<Seed> {
    frontier
        .iter()
        .map(|candidate| Seed {
            document_id: candidate.hit.document_id,
            jev_score: candidate.jev_score,
            content: candidate.hit.content.clone(),
        })
        .collect()
}

fn retrieval_trace(
    stage: &'static str,
    hop: u32,
    candidates: &[Candidate],
    terms: &[ExpansionTerm],
    queries: Vec<ExpansionQuery>,
) -> TraceEntry {
    TraceEntry::Retrieval(RetrievalTrace {
        stage,
        hop,
        count: candidates.len(),
        candidate_document_ids: candidates
            .iter()
            .map(|candidate| candidate.hit.document_id)
            .collect(),
        candidate_ids: candidates
            .iter()
            .map(|candidate| candidate.hit.id)
            .collect(),
        terms: terms.iter().map(|term| term.term.clone()).collect(),
        term_scores: terms.to_vec(),
        expansion_queries: queries,
    })
}

/// The index identity a [`search`] pins for its whole run.
///
/// A rebuild can land between two hops, so the hop that retrieves and the
/// judge round that scores it could otherwise describe two corpora.  Every hop
/// boundary re-reads two facts from the file — the corpus `signature` and the
/// recorded provenance (`rust_index_metadata`) — so a search that spans a
/// rebuild is refused even when no query runs between the hops.
///
/// This is narrower than the reader pool's identity check, which also compares
/// the `index_statistics` row at query time: a same-signature statistics change
/// from a stale caller-supplied fingerprint is the pool's to catch, not this
/// pin's.  A file whose journal is hot inspects as an empty identity
/// (`signature: None`, no provenance) rather than as a read failure, so the pin
/// does not itself refuse such a file; the first query reports what opening it
/// finds.
///
/// Re-reading the identity opens the file read-only once per boundary; the
/// metadata tables are small, so the cost does not follow the corpus size.
struct Generation {
    signature: Option<String>,
    provenance: Option<BTreeMap<String, String>>,
}

impl Generation {
    /// The identity of `index` at search start.
    ///
    /// An `inspect` failure — a file SQLite cannot read as a database — is
    /// reported as [`SearchError::IndexChanged`]: the search must not run
    /// unpinned.  A hot journal is not such a failure; it inspects as an empty
    /// identity, per [`Generation`].
    fn pin(index: &CorpusIndex) -> Result<Self, SearchError> {
        let existing = sag2_index::inspect(index.path()).map_err(|_| SearchError::IndexChanged)?;
        Ok(Generation {
            signature: existing.signature,
            provenance: existing.rust_metadata,
        })
    }

    /// Refuse when `index` is no longer the generation [`pin`](Self::pin)
    /// read, or when it cannot be re-read as one.
    fn verify(&self, index: &CorpusIndex) -> Result<(), SearchError> {
        let current = Generation::pin(index)?;
        if current.signature == self.signature && current.provenance == self.provenance {
            Ok(())
        } else {
            Err(SearchError::IndexChanged)
        }
    }
}

/// Stop a run whose [`SearchOptions::cancel`] token was tripped.
fn check_cancelled(options: &SearchOptions) -> Result<(), SearchError> {
    match &options.cancel {
        Some(token) if token.is_cancelled() => Err(SearchError::Cancelled),
        _ => Ok(()),
    }
}

/// `sag2.py:930-1043` `search_sag2`.
pub fn search(
    index: &CorpusIndex,
    judge: &dyn Judge,
    query: &str,
    options: &SearchOptions,
) -> Result<SearchResult, SearchError> {
    if options.max_hops > 2 {
        return Err(SearchError::Hops(options.max_hops));
    }
    let started = Instant::now();
    let generation = Generation::pin(index)?;
    let mut retained = IdMap::new();
    let mut carried = IdMap::new();
    let mut protected = IdMap::new();
    let mut latest = IdMap::new();
    let mut expanded: BTreeSet<i64> = BTreeSet::new();
    let mut seen: BTreeSet<i64> = BTreeSet::new();
    let mut frontier: Vec<Candidate> = Vec::new();
    let mut trace: Vec<TraceEntry> = Vec::new();
    let mut baseline: Vec<Candidate> = Vec::new();
    let mut usage = Usage::default();

    let expression = index.match_query_with(options.query_mode, query)?;
    if expression.is_empty() {
        check_cancelled(options)?;
        return finish(index, &retained, baseline, trace, usage, started, options);
    }
    for hop in 0..=options.max_hops as u32 {
        check_cancelled(options)?;
        if hop > 0 {
            generation.verify(index)?;
        }
        if hop > 0 && frontier.is_empty() {
            break;
        }
        let terms = if hop > 0 {
            index.expansion_terms(query, &seeds(&frontier), options.expansion_term_limit)?
        } else {
            Vec::new()
        };
        if hop > 0 && terms.is_empty() {
            break;
        }
        let (hits, queries) = if hop > 0 {
            let (hits, queries) = index.retrieve_expansion_scoped(
                &expression,
                &terms,
                &seen,
                options.candidate_k,
                options.scope.as_deref(),
            )?;
            (
                hits.into_iter().map(|hit| hit.hit).collect::<Vec<_>>(),
                queries,
            )
        } else {
            (
                index.retrieve_scoped(
                    &expression,
                    &seen,
                    options.candidate_k,
                    None,
                    options.scope.as_deref(),
                )?,
                Vec::new(),
            )
        };
        let candidates: Vec<Candidate> = hits
            .into_iter()
            .enumerate()
            .map(|(position, hit)| Candidate {
                hit,
                hop,
                fusion_score: 1.0 / (61.0 + position as f64),
                jev_score: 0.0,
                jev_model: None,
                previous_jev_score: None,
            })
            .collect();
        trace.push(retrieval_trace(
            if hop > 0 { "expansion" } else { "bm25" },
            hop,
            &candidates,
            &terms,
            queries,
        ));
        if candidates.is_empty() {
            break;
        }
        if hop == 0 {
            baseline = candidates.clone();
            protected = IdMap::from_candidates(candidates.iter().take(5).cloned());
        }
        carried.extend(frontier.iter().cloned());
        let mut evidence = if hop > 0 {
            merged(
                carried.values(),
                candidates[..options.seed_k.min(candidates.len())].iter(),
            )
            .into_iter()
            .cloned()
            .collect()
        } else {
            Vec::new()
        };
        let mut pool = if hop > 0 {
            merged_pool(&protected, &carried, &candidates)
        } else {
            // Hop 0 has no other reader of the list: it moves into the pool.
            candidates
        };
        if hop == 2 {
            let carried_candidates: Vec<&Candidate> = pool
                .iter()
                .filter(|candidate| latest.contains(candidate.hit.id))
                .collect();
            let incoming: Vec<&Candidate> = pool
                .iter()
                .filter(|candidate| !latest.contains(candidate.hit.id))
                .take(20)
                .collect();
            let mut previous: Vec<&Candidate> = latest.values().collect();
            previous.sort_by(|left, right| {
                right
                    .jev_score
                    .partial_cmp(&left.jev_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| left.hit.id.cmp(&right.hit.id))
            });
            let history = merged(carried_candidates.iter().copied(), previous.iter().copied());
            let keep = pool.len().saturating_sub(incoming.len()).min(history.len());
            let mut next: Vec<Candidate> = history[..keep]
                .iter()
                .map(|candidate| (*candidate).clone())
                .collect();
            next.extend(incoming.iter().map(|candidate| (*candidate).clone()));
            pool = next;
            evidence = ranked(&retained)
                .into_iter()
                .take(10)
                .map(|candidate| {
                    let mut candidate = candidate.clone();
                    candidate.previous_jev_score = Some(candidate.jev_score);
                    candidate
                })
                .collect();
        }
        let (scored, round_usage) =
            judge.score_owned(query, pool, &evidence, options.context.as_ref())?;
        let judged = scored.len();
        for candidate in &scored {
            seen.insert(candidate.hit.id);
        }
        retained = IdMap::from_candidates(scored.iter().cloned());
        latest.extend(scored);
        accumulate(&mut usage, hop, &round_usage);
        trace.push(TraceEntry::Judge(JudgeTrace {
            hop,
            count: judged,
            carried_seed_count: carried.len(),
            protected_bm25_count: protected.len(),
            evidence_ids: evidence.iter().map(|candidate| candidate.hit.id).collect(),
            scores: ranked(&retained)
                .into_iter()
                .map(|candidate| TraceScore {
                    id: candidate.hit.id,
                    score: candidate.jev_score,
                })
                .collect(),
            batches: round_usage.batches.clone(),
        }));
        frontier = ranked(&retained)
            .into_iter()
            .filter(|candidate| !expanded.contains(&candidate.hit.id))
            .take(options.seed_k)
            .cloned()
            .collect();
        expanded.extend(frontier.iter().map(|candidate| candidate.hit.id));
    }
    check_cancelled(options)?;
    generation.verify(index)?;
    finish(index, &retained, baseline, trace, usage, started, options)
}

/// `sag2.py:915-921` + `:946`: sum the counters and tag each batch with its hop.
fn accumulate(usage: &mut Usage, hop: u32, round: &RoundUsage) {
    usage.requests += round.requests;
    usage.judgments += round.judgments;
    usage.input_tokens += round.input_tokens;
    usage.output_tokens += round.output_tokens;
    usage.batches.extend(
        round
            .batches
            .iter()
            .cloned()
            .map(|detail| UsageBatch { hop, detail }),
    );
    // A skipped candidate is not scored, so it never reaches the trace; the
    // aggregate is the only record a `search()` caller gets of it.
    usage.skipped_ids.extend(round.skipped_ids.iter().copied());
}

/// `sag2.py:1034-1043`.
fn finish(
    index: &CorpusIndex,
    retained: &IdMap,
    baseline: Vec<Candidate>,
    trace: Vec<TraceEntry>,
    usage: Usage,
    started: Instant,
    options: &SearchOptions,
) -> Result<SearchResult, SearchError> {
    let ordered = ranked(retained);
    let take = ordered.len().min(options.candidate_k);
    let reordered: Vec<Candidate> = match options.final_ranking {
        FinalRanking::Dpp => {
            let head = take.min(10);
            let mut head_candidates: Vec<Candidate> = ordered[..head]
                .iter()
                .map(|candidate| (*candidate).clone())
                .collect();
            rank_dpp(&mut head_candidates, &index.statistics().diversity_idf)?;
            head_candidates.extend(
                ordered[head..take]
                    .iter()
                    .map(|candidate| (*candidate).clone()),
            );
            head_candidates
        }
        FinalRanking::Relevance => ordered[..take]
            .iter()
            .map(|candidate| (*candidate).clone())
            .collect(),
    };
    Ok(SearchResult {
        candidates: reordered,
        baseline,
        trace,
        usage,
        elapsed_ms: started.elapsed().as_millis() as u64,
        algorithm: "SAG2",
    })
}
