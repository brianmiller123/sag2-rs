//! The opt-in relationship graph: per-document term profiles and their
//! TF-IDF cosine edges (`S7-10`).
//!
//! This is the port of W's `explore` module without its persistence: W stores
//! `(document.id, document.hash, EXPLORE_SUMMARY_VERSION)`-keyed summaries in
//! its product database, while this port caches them in a JSON side-car next
//! to the index.  The default index is never written: Gate D compares
//! `sqlite_master` and requires an equal `rust_index_metadata` key set, so a
//! summary table in the certified index would be a difference even when no
//! query reads it.
//!
//! # Profile
//!
//! One summary per document, at most [`SUMMARY_TERM_LIMIT`] terms:
//!
//! * title terms carry a `+1.5` boost and heading terms `+0.5`; a term in the
//!   body alone keeps `1.0`;
//! * copyright/footer lines and, for a code or config file, import lines (and
//!   their continuations) are dropped before the body is tokenised;
//! * terms shorter than two code points or all-numeric are dropped;
//! * the index's own tokeniser produces the terms — the profile's stopword
//!   and content filters apply, and no W stop list is copied.
//!
//! # Edges
//!
//! A term's weight is `boost * (1 + ln(count)) * idf`, with
//! `idf = ln(1 + (N - df + 0.5) / (df + 0.5))`; the document vector is
//! L2-normalised and an edge's score is the cosine of two vectors.  Per-term
//! posting lists keep the [`POSTING_LIMIT`] strongest documents, the candidate
//! list is cut to [`CANDIDATE_LIMIT`], and evidence is the shared terms after
//! subsumption (a term that is a proper substring of another shared term is
//! dropped), at most [`EVIDENCE_TERM_LIMIT`] of them.  An edge is rejected
//! when the cosine is not positive, the evidence is empty, or it holds one
//! shared term shorter than four code points.  Each document keeps its
//! [`EDGE_LIMIT`] strongest edges.
//!
//! The computation is on demand and always reads the source through the
//! sha256-verified path (a contentless index) or the stored `full_doc` (a
//! materialised one), so a file changed since the build is refused exactly as
//! a search would refuse it.  The side-car only avoids re-tokenising an
//! unchanged document.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::retrieve::sha256_hex;
use crate::{AnalysisError, CorpusIndex, QueryError};

/// The most terms a document summary keeps.
pub const SUMMARY_TERM_LIMIT: usize = 64;

/// The most edges one document keeps, and therefore the largest `limit`.
pub const EDGE_LIMIT: usize = 5;

/// The most evidence terms one edge reports.
pub const EVIDENCE_TERM_LIMIT: usize = 16;

/// The most documents a term's posting list keeps.
pub const POSTING_LIMIT: usize = 101;

/// The most candidate documents one query accumulates before scoring.
pub const CANDIDATE_LIMIT: usize = 100;

/// The side-car format and profile-algorithm version.
pub const EXPLORE_VERSION: &str = "sag2-explore-v1";

/// The title boost (`text.rs:130`).
const TITLE_BOOST: f64 = 1.5;

/// The heading boost (`text.rs:130`).
const HEADING_BOOST: f64 = 0.5;

/// One term of a document's profile: how often it occurs and its boost.
#[derive(Debug, Clone, PartialEq)]
struct SummaryTerm {
    /// The term, as the index's tokeniser emitted it.
    term: String,
    /// Occurrences in the title, headings and filtered body.
    count: u32,
    /// `1.0 + 1.5·[in title] + 0.5·[in heading]`.
    boost: f64,
}

impl SummaryTerm {
    /// `boost * (1 + ln(count))`, the term frequency the edge weight scales.
    fn strength(&self) -> f64 {
        self.boost * (1.0 + f64::from(self.count).ln())
    }
}

/// One related document and the terms that relate it.
#[derive(Debug, Clone, PartialEq)]
pub struct RelatedDocument {
    /// The related document's id.
    pub document_id: i64,
    /// Its title.
    pub title: String,
    /// Its stored relative path, when the index stores a path map.
    pub path: Option<String>,
    /// The cosine of the two TF-IDF vectors.
    pub score: f64,
    /// Up to [`EVIDENCE_TERM_LIMIT`] shared terms, most contributive first.
    pub evidence: Vec<String>,
}

/// A failure of the relationship graph.
#[derive(Debug)]
#[non_exhaustive]
pub enum ExploreError {
    /// A read of the index or of a source file failed.
    Query(QueryError),
    /// The index's tokeniser failed (a dictionary profile without a dictionary).
    Analysis(AnalysisError),
    /// `document_id` is not a document of this index.
    UnknownDocument {
        /// The id the caller asked for.
        document_id: i64,
    },
}

impl std::fmt::Display for ExploreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExploreError::Query(error) => write!(formatter, "{error}"),
            ExploreError::Analysis(error) => write!(formatter, "{error}"),
            ExploreError::UnknownDocument { document_id } => {
                write!(formatter, "the index has no document {document_id}")
            }
        }
    }
}

impl std::error::Error for ExploreError {}

impl From<QueryError> for ExploreError {
    fn from(error: QueryError) -> Self {
        ExploreError::Query(error)
    }
}

impl From<AnalysisError> for ExploreError {
    fn from(error: AnalysisError) -> Self {
        ExploreError::Analysis(error)
    }
}

/// The documents most related to `document_id`.
///
/// The graph is computed on demand over the whole index: every document's
/// profile contributes to the corpus-wide `df`/`idf`, so the answer is the one
/// a full graph build would give for this document.  `limit` is clamped to
/// [`EDGE_LIMIT`], and a zero limit returns no rows without reading anything.
///
/// A contentless index reads every source file through its stored sha256, so
/// a changed or missing file fails the call with
/// [`QueryError::SourceChanged`]/[`QueryError::SourceIo`] instead of relating
/// stale text.  A materialised index reads `chunks.full_doc`.  The profile
/// cache is a `<index>.explore.json` side-car (see [`EXPLORE_VERSION`]); it is
/// read when it matches the index's analysis identity and a document's
/// verified digest, and rewritten best-effort, so a read-only index directory
/// still answers.
pub fn related_documents(
    index: &CorpusIndex,
    document_id: i64,
    limit: usize,
) -> Result<Vec<RelatedDocument>, ExploreError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let limit = limit.min(EDGE_LIMIT);
    let source_dir = index.source_dir().map(Path::to_path_buf);
    let mut session = index.pool.session()?;
    let ids = session.explore_document_ids()?;
    if !ids.contains(&document_id) {
        return Err(ExploreError::UnknownDocument { document_id });
    }

    let mut cache = SideCar::load(index.path(), index.token_identity.as_ref());
    let mut documents: Vec<DocumentProfile> = Vec::with_capacity(ids.len());
    for id in &ids {
        let Some((title, headings)) = session.explore_title_headings(*id)? else {
            return Err(ExploreError::UnknownDocument { document_id: *id });
        };
        let (path, version, body) = match source_dir.as_deref() {
            Some(root) => {
                let source = session.source_document(root, *id)?;
                (Some(source.path), source.version, source.content)
            }
            None => {
                let body = session
                    .explore_full_document(*id, &title)?
                    .ok_or(ExploreError::UnknownDocument { document_id: *id })?;
                let version = sha256_hex(body.as_bytes());
                (None, version, body)
            }
        };
        let fingerprint = document_fingerprint(&version, &title, &headings);
        let terms = match cache.take(*id, &fingerprint) {
            Some(terms) => terms,
            None => {
                let terms = summarize(
                    index,
                    &body,
                    &title,
                    &headings,
                    path.as_deref().unwrap_or(&title),
                )?;
                cache.put(*id, fingerprint, &terms);
                terms
            }
        };
        documents.push(DocumentProfile {
            id: *id,
            title,
            path,
            terms,
        });
    }
    drop(session);
    cache.store(index.path());

    let query = ids
        .iter()
        .position(|id| *id == document_id)
        .expect("the requested id is in the document list");
    Ok(graph(&documents, query, limit))
}

/// One document's cached or freshly computed profile.
struct DocumentProfile {
    id: i64,
    title: String,
    path: Option<String>,
    terms: Vec<SummaryTerm>,
}

/// Build `query`'s edges over the whole corpus.
fn graph(documents: &[DocumentProfile], query: usize, limit: usize) -> Vec<RelatedDocument> {
    let vectors = vectors(documents);
    let postings = postings(&vectors);
    let query_vector = &vectors[query];
    let norm = query_vector.norm;
    if norm <= 0.0 {
        return Vec::new();
    }

    // Accumulate in profile order (score, then term), never in `HashMap`
    // order: the sums are `f64`, so iteration order would change the last
    // digits and could reorder ties between runs.
    let mut dots: HashMap<usize, f64> = HashMap::new();
    let mut shared: HashMap<usize, Vec<(String, f64)>> = HashMap::new();
    for term in &documents[query].terms {
        let Some(weight) = query_vector.weights.get(&term.term) else {
            continue;
        };
        let Some(list) = postings.get(term.term.as_str()) else {
            continue;
        };
        for (other, other_weight) in list {
            if *other == query {
                continue;
            }
            *dots.entry(*other).or_insert(0.0) += weight * other_weight;
            shared
                .entry(*other)
                .or_default()
                .push((term.term.clone(), weight * other_weight));
        }
    }

    let mut candidates: Vec<(usize, f64)> = dots.into_iter().collect();
    candidates.sort_by(|left, right| {
        right
            .1
            .total_cmp(&left.1)
            .then_with(|| left.0.cmp(&right.0))
    });
    candidates.truncate(CANDIDATE_LIMIT);

    let mut related = Vec::new();
    for (other, dot) in candidates {
        let other_norm = vectors[other].norm;
        if other_norm <= 0.0 {
            continue;
        }
        let score = dot / (norm * other_norm);
        if score <= 0.0 || !score.is_finite() {
            continue;
        }
        let mut evidence = shared.remove(&other).unwrap_or_default();
        evidence.sort_by(|left, right| {
            right
                .1
                .total_cmp(&left.1)
                .then_with(|| left.0.cmp(&right.0))
        });
        // Subsumption: a shared term that is a proper substring of another
        // shared term is represented by the longer one (`explore.rs:243-250`).
        let maximal: Vec<(String, f64)> = evidence
            .iter()
            .filter(|(term, _)| {
                !evidence
                    .iter()
                    .any(|(other_term, _)| other_term != term && other_term.contains(term.as_str()))
            })
            .cloned()
            .collect();
        let longest = maximal
            .iter()
            .map(|(term, _)| term.chars().count())
            .max()
            .unwrap_or(0);
        if maximal.is_empty() || (maximal.len() == 1 && longest < 4) {
            continue;
        }
        let evidence = maximal
            .into_iter()
            .take(EVIDENCE_TERM_LIMIT)
            .map(|(term, _)| term)
            .collect();
        related.push(RelatedDocument {
            document_id: documents[other].id,
            title: documents[other].title.clone(),
            path: documents[other].path.clone(),
            score,
            evidence,
        });
    }
    related.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.document_id.cmp(&right.document_id))
    });
    related.truncate(limit);
    related
}

/// One document's L2-normalised TF-IDF vector.
struct Vector {
    weights: HashMap<String, f64>,
    norm: f64,
}

/// Weight every document's profile with the corpus-wide `df`.
///
/// `df` counts documents, not occurrences, so the profile's capped term list
/// is the document's whole vocabulary for this statistic.  The squared sums
/// run in profile order (score, then term), matching W's deterministic
/// document order rather than a hash map's.
fn vectors(documents: &[DocumentProfile]) -> Vec<Vector> {
    let total = documents.len() as f64;
    let mut df: HashMap<&str, usize> = HashMap::new();
    for document in documents {
        for term in &document.terms {
            *df.entry(term.term.as_str()).or_insert(0) += 1;
        }
    }
    documents
        .iter()
        .map(|document| {
            let mut weights = HashMap::with_capacity(document.terms.len());
            let mut squared = 0.0;
            for term in &document.terms {
                let document_frequency = *df.get(term.term.as_str()).unwrap_or(&1) as f64;
                let idf =
                    (1.0 + (total - document_frequency + 0.5) / (document_frequency + 0.5)).ln();
                let weight = term.strength() * idf;
                squared += weight * weight;
                weights.insert(term.term.clone(), weight);
            }
            Vector {
                weights,
                norm: squared.sqrt(),
            }
        })
        .collect()
}

/// Invert the vectors into per-term posting lists of the strongest documents.
fn postings(vectors: &[Vector]) -> HashMap<&str, Vec<(usize, f64)>> {
    let mut postings: HashMap<&str, Vec<(usize, f64)>> = HashMap::new();
    for (index, vector) in vectors.iter().enumerate() {
        for (term, weight) in &vector.weights {
            postings
                .entry(term.as_str())
                .or_default()
                .push((index, *weight));
        }
    }
    for list in postings.values_mut() {
        list.sort_by(|left, right| {
            right
                .1
                .total_cmp(&left.1)
                .then_with(|| left.0.cmp(&right.0))
        });
        list.truncate(POSTING_LIMIT);
    }
    postings
}

/// Build one document's summary from its title, headings and body.
///
/// `path` selects the import-line filter: only a code/config file has import
/// syntax (`is_code_path`).  A materialised index stores no path map, so its
/// caller passes the title; a suffix-less title therefore does not enable the
/// filter.
fn summarize(
    index: &CorpusIndex,
    body: &str,
    title: &str,
    headings: &[String],
    path: &str,
) -> Result<Vec<SummaryTerm>, ExploreError> {
    let mut counts: HashMap<String, u32> = HashMap::new();
    let mut title_terms: HashSet<String> = HashSet::new();
    let mut heading_terms: HashSet<String> = HashSet::new();

    for token in index.tokenize(title)?.iter() {
        if keep_term(token) {
            *counts.entry(token.clone()).or_insert(0) += 1;
            title_terms.insert(token.clone());
        }
    }
    for heading in headings {
        for token in index.tokenize(heading)?.iter() {
            if keep_term(token) {
                *counts.entry(token.clone()).or_insert(0) += 1;
                heading_terms.insert(token.clone());
            }
        }
    }
    let filtered = filter_body(body, sag2_core::is_code_path(path));
    for token in index.tokenize(&filtered)?.iter() {
        if keep_term(token) {
            *counts.entry(token.clone()).or_insert(0) += 1;
        }
    }

    let mut terms: Vec<SummaryTerm> = counts
        .into_iter()
        .map(|(term, count)| {
            let mut boost = 1.0;
            if title_terms.contains(&term) {
                boost += TITLE_BOOST;
            }
            if heading_terms.contains(&term) {
                boost += HEADING_BOOST;
            }
            SummaryTerm { term, count, boost }
        })
        .collect();
    terms.sort_by(|left, right| {
        right
            .strength()
            .total_cmp(&left.strength())
            .then_with(|| left.term.cmp(&right.term))
    });
    terms.truncate(SUMMARY_TERM_LIMIT);
    Ok(terms)
}

/// Whether a token is a summary term: two or more code points, not all numeric.
///
/// The index's tokeniser has already dropped stopwords and content-free
/// tokens; this is the reference's per-term minimum (`text.rs:119-121`) without
/// its hard-coded language lists.
fn keep_term(term: &str) -> bool {
    let mut characters = 0;
    let mut numeric = true;
    for character in term.chars() {
        characters += 1;
        if !character.is_numeric() {
            numeric = false;
        }
    }
    characters >= 2 && !numeric
}

/// Drop boilerplate lines before the body is tokenised (`text.rs:101-116`).
///
/// The copyright/footer prefixes are the reference's.  The import prefixes
/// apply only when `code` is set: in prose a line may begin with ordinary
/// words such as `Use` or `From`, and the chunker's file-kind gate is the same
/// one that selects code splitting.  An import continued with a trailing
/// backslash, or a parenthesised import list, is dropped with its header.
fn filter_body(body: &str, code: bool) -> String {
    let mut kept = String::with_capacity(body.len());
    let mut continuation = false;
    let mut parentheses = 0_usize;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if continuation {
            continuation = trimmed.ends_with('\\');
            continue;
        }
        if parentheses > 0 {
            parentheses = depth_after(parentheses, line);
            continue;
        }
        if is_boilerplate(trimmed) {
            continue;
        }
        if code && is_import(trimmed) {
            let depth = depth_after(0, line);
            if depth > 0 {
                parentheses = depth;
            } else if trimmed.ends_with('\\') {
                continuation = true;
            }
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    kept
}

/// The parenthesis depth after `line`, never below zero.
fn depth_after(depth: usize, line: &str) -> usize {
    let opened = line.bytes().filter(|byte| *byte == b'(').count();
    let closed = line.bytes().filter(|byte| *byte == b')').count();
    depth.saturating_add(opened).saturating_sub(closed)
}

/// The reference's copyright/footer prefixes (`text.rs:101-116`).
fn is_boilerplate(line: &str) -> bool {
    const PREFIXES: [&str; 5] = [
        "copyright ",
        "©",
        "all rights reserved",
        "版权所有",
        "免责声明",
    ];
    PREFIXES
        .iter()
        .any(|prefix| starts_with_ascii_case_insensitive(line, prefix))
}

/// The reference's import prefixes (`text.rs:104-114`), plus Rust's `pub use`.
fn is_import(line: &str) -> bool {
    const PREFIXES: [&str; 6] = [
        "import ", "from ", "use ", "pub use ", "#include", "import{",
    ];
    PREFIXES.iter().any(|prefix| line.starts_with(prefix))
}

/// Whether `text` starts with `prefix`, folding ASCII case only.
///
/// The byte comparison is exact for the multi-byte prefixes (`©` and the CJK
/// lines), so it cannot split a code point.
fn starts_with_ascii_case_insensitive(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// A digest of everything the profile reads besides the analysis identity.
///
/// The source digest alone would miss a title or heading change on a
/// hand-edited index; folding both in keeps a cache entry bound to the exact
/// inputs its terms came from.
fn document_fingerprint(version: &str, title: &str, headings: &[String]) -> String {
    let mut input = String::with_capacity(version.len() + title.len() + headings.len() * 16);
    input.push_str(version);
    input.push('\0');
    input.push_str(title);
    for heading in headings {
        input.push('\0');
        input.push_str(heading);
    }
    sha256_hex(input.as_bytes())
}

/// The on-disk profile cache.
///
/// The shape is internal and versioned by [`EXPLORE_VERSION`]; it uses
/// `serde_json`'s `Value` (already a dependency) rather than a derive, so
/// adding the cache does not move `serde` from `dev-dependencies` into the
/// library's dependency graph.
#[derive(Debug)]
struct SideCar {
    version: String,
    analysis: String,
    documents: BTreeMap<i64, CachedDocument>,
}

/// One document's cached profile and the digest of its inputs.
#[derive(Debug)]
struct CachedDocument {
    fingerprint: String,
    terms: Vec<CachedTerm>,
}

/// One cached term, in the same shape as [`SummaryTerm`].
#[derive(Debug)]
struct CachedTerm {
    term: String,
    count: u32,
    boost: f64,
}

impl From<&SummaryTerm> for CachedTerm {
    fn from(term: &SummaryTerm) -> Self {
        CachedTerm {
            term: term.term.clone(),
            count: term.count,
            boost: term.boost,
        }
    }
}

impl From<CachedTerm> for SummaryTerm {
    fn from(term: CachedTerm) -> Self {
        SummaryTerm {
            term: term.term,
            count: term.count,
            boost: term.boost,
        }
    }
}

impl SideCar {
    /// `<index>.explore.json`, beside the index and outside its schema.
    fn path(index: &Path) -> PathBuf {
        let mut name = index
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("index"))
            .to_os_string();
        name.push(".explore.json");
        index.with_file_name(name)
    }

    /// The cache if it matches this algorithm and analysis identity, else empty.
    fn load(index: &Path, analysis: &str) -> SideCar {
        let empty = || SideCar {
            version: EXPLORE_VERSION.to_owned(),
            analysis: analysis.to_owned(),
            documents: BTreeMap::new(),
        };
        let Ok(bytes) = fs::read(SideCar::path(index)) else {
            return empty();
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return empty();
        };
        let Some(cache) = SideCar::from_value(&value) else {
            return empty();
        };
        if cache.version != EXPLORE_VERSION || cache.analysis != analysis {
            return empty();
        }
        cache
    }

    /// Read the cache document from its JSON object; `None` on any shape drift.
    fn from_value(value: &serde_json::Value) -> Option<SideCar> {
        let version = value.get("version")?.as_str()?.to_owned();
        let analysis = value.get("analysis")?.as_str()?.to_owned();
        let entries = value.get("documents")?.as_object()?;
        let mut documents = BTreeMap::new();
        for (key, entry) in entries {
            let document_id: i64 = key.parse().ok()?;
            let fingerprint = entry.get("fingerprint")?.as_str()?.to_owned();
            let terms = entry.get("terms")?.as_array()?;
            let mut cached_terms = Vec::with_capacity(terms.len());
            for term in terms {
                cached_terms.push(CachedTerm {
                    term: term.get("term")?.as_str()?.to_owned(),
                    count: u32::try_from(term.get("count")?.as_u64()?).ok()?,
                    boost: term.get("boost")?.as_f64()?,
                });
            }
            documents.insert(
                document_id,
                CachedDocument {
                    fingerprint,
                    terms: cached_terms,
                },
            );
        }
        Some(SideCar {
            version,
            analysis,
            documents,
        })
    }

    /// The cache as the JSON object [`from_value`](Self::from_value) reads.
    fn to_value(&self) -> serde_json::Value {
        let mut documents = serde_json::Map::new();
        for (document_id, document) in &self.documents {
            let terms: Vec<serde_json::Value> = document
                .terms
                .iter()
                .map(|term| {
                    serde_json::json!({
                        "term": term.term,
                        "count": term.count,
                        "boost": term.boost,
                    })
                })
                .collect();
            documents.insert(
                document_id.to_string(),
                serde_json::json!({
                    "fingerprint": document.fingerprint,
                    "terms": terms,
                }),
            );
        }
        serde_json::json!({
            "version": self.version,
            "analysis": self.analysis,
            "documents": serde_json::Value::Object(documents),
        })
    }

    /// Take one document's cached profile, dropping a stale entry.
    fn take(&mut self, document_id: i64, fingerprint: &str) -> Option<Vec<SummaryTerm>> {
        let cached = self.documents.remove(&document_id)?;
        if cached.fingerprint != fingerprint {
            return None;
        }
        Some(cached.terms.into_iter().map(SummaryTerm::from).collect())
    }

    /// Remember one document's profile for this run's write.
    fn put(&mut self, document_id: i64, fingerprint: String, terms: &[SummaryTerm]) {
        self.documents.insert(
            document_id,
            CachedDocument {
                fingerprint,
                terms: terms.iter().map(CachedTerm::from).collect(),
            },
        );
    }

    /// Write the cache beside the index, atomically and best-effort.
    ///
    /// A read-only directory or a failed rename only costs the next call its
    /// tokenisation; the graph answer does not depend on the cache.
    fn store(&self, index: &Path) {
        let path = SideCar::path(index);
        let Ok(bytes) = serde_json::to_vec(&self.to_value()) else {
            return;
        };
        let mut temporary = path.as_os_str().to_os_string();
        temporary.push(format!(".tmp-{}", std::process::id()));
        let temporary = PathBuf::from(temporary);
        if fs::write(&temporary, bytes).is_ok() && fs::rename(&temporary, &path).is_ok() {
            return;
        }
        let _ = fs::remove_file(&temporary);
    }
}
