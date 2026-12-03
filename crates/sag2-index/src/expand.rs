//! Gate B: `expansion_terms` and `retrieve_expansion` (`sag2.py:585-754`).
//!
//! Both functions are pure functions of the corpus statistics, the FTS index
//! and their arguments; the only state they share with the reference is the
//! `frequency` memo (`self.frequencies` in Python), which is what
//! [`CorpusIndex::frequency`] keeps.
//!
//! The order-sensitive parts are load-bearing (design §1.2/§13):
//!
//! * `ranked` is insertion-ordered: the first seed that produces a term fixes
//!   its position and a later higher score replaces the value **in place**, so
//!   the final stable `sorted` keeps insertion order for exact ties.
//! * `context` is a naive left fold (`sag2.py:626-635`), not a compensated
//!   `sum()`: the summation order of `dict.fromkeys(tokenize(text))` matters.
//! * `hits` interleave round-robin by rank over the term lists, not term by
//!   term.
//!
//! R5 platform assumption: the `ln` values here (`sag2.py:629/643/652`) and in
//! `rank_dpp` are Rust `f64::ln` against CPython's `math.log`.  Gate B compares
//! the resulting bits, but only for the arguments its fixtures reach; outside
//! that sample equality rests on the platform libm rounding these operations
//! identically to the reference build.

use sag2_core::{names, quote_term, AnalysisError, Profile, QueryMode};
use sag2_json::{compact_json, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::pool::Session;
use crate::retrieve::{QueryError, RankRequest, RankedRow};
use crate::CorpusIndex;

/// `sag2.py:590,612` `" ".join(tokenize(...))`, with the index's own pipeline.
fn tokenized_phrase(index: &CorpusIndex, text: &str) -> Result<String, AnalysisError> {
    Ok(index.tokenize(text)?.join(" "))
}

/// One seed sentence as the reference builds it: the raw text plus the words
/// `expansion_terms` counts (`sag2.py:608-617`).
struct Sentence {
    text: String,
    words: Vec<String>,
}

/// `sag2.py:585-663`'s seed input (`seed["document_id"]`, `seed["jev_score"]`,
/// `seed["content"]`).
#[derive(Debug, Clone, PartialEq)]
pub struct Seed {
    /// The seed chunk's document id.
    pub document_id: i64,
    /// The judge score the seed was ranked by.
    pub jev_score: f64,
    /// The seed chunk's content.
    pub content: String,
}

/// `"name_phrase"` when the term came from a `NAMES` match (`sag2.py:649`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpansionKind {
    /// A term produced by a `NAMES` phrase match.
    NamePhrase,
    /// A term produced by a seed sentence's word.
    Word,
}

impl ExpansionKind {
    /// The wire name (`"name_phrase"` / `"word"`).
    pub fn as_str(self) -> &'static str {
        match self {
            ExpansionKind::NamePhrase => "name_phrase",
            ExpansionKind::Word => "word",
        }
    }
}

/// One entry of `expansion_terms`' ordered result.
#[derive(Debug, Clone, PartialEq)]
pub struct ExpansionTerm {
    /// The expansion term.
    pub term: String,
    /// The weighted score (`sag2.py:659`).
    pub score: f64,
    /// The unweighted score before seed weighting.
    pub unweighted_score: f64,
    /// The seed-derived weight.
    pub seed_weight: f64,
    /// The seed's judge score.
    pub seed_jev_score: f64,
    /// The term's inverse document frequency (`sag2.py:643`).
    ///
    /// `math.log(1 + (total - frequency + 0.5) / (frequency + 0.5))`, the
    /// factor the unweighted score multiplies.  It is stored rather than
    /// recomputed so a differential dump can compare the value the scoring
    /// actually used.
    pub idf: f64,
    /// `self.frequency(term)`.
    pub term_frequency: i64,
    /// The number of documents the term matches.
    pub document_frequency: i64,
    /// The query-context multiplier for the term.
    pub query_context_score: f64,
    /// The document the term was expanded from.
    pub seed_document_id: i64,
    /// Whether the term came from a name phrase or a word.
    pub kind: ExpansionKind,
    /// The matched `NAMES` text verbatim, for `name_phrase` terms only.
    pub name: Option<String>,
}

/// One `selected[]` entry of `retrieve_expansion`'s per-term record.
#[derive(Debug, Clone, PartialEq)]
pub struct Selected {
    /// The selected chunk's document id.
    pub document_id: i64,
    /// Its rank in that term's BM25 retrieval.
    pub bm25_rank: usize,
    /// Its BM25 score.
    pub bm25_score: f64,
}

/// One `queries[]` entry (`sag2.py:723-733`).
#[derive(Debug, Clone, PartialEq)]
pub struct ExpansionQuery {
    /// The expansion term this query was built for.
    pub term: String,
    /// The term's rank in `expansion_terms`.
    pub term_rank: usize,
    /// Whether the term came from a name phrase or a word.
    pub kind: ExpansionKind,
    /// The FTS5 `MATCH` expression.
    pub match_expression: String,
    /// The ranking expression the query ran with.
    pub ranking_expression: String,
    /// How many rows the term retrieved.
    pub retrieved_count: usize,
    /// The rows the reference selected, in order.
    pub selected: Vec<Selected>,
}

/// One `hits[]` entry: the retrieved row plus the §1.2 attribution fields.
///
/// Python merges the chunk row and the attribution into one dict
/// (`sag2.py:741-746`); `hit` is that row and the three fields after it are the
/// attribution Gate B compares.  `search_sag2` needs the full row (the judge
/// payload reads `title`/`heading`/`content`).
#[derive(Debug, Clone, PartialEq)]
pub struct ExpansionHit {
    /// The chunk id.
    pub id: i64,
    /// The chunk's document id.
    pub document_id: i64,
    /// The hit's score in the per-term retrieval.
    pub score: f64,
    /// The expansion term that produced it.
    pub expansion_term: String,
    /// The term's rank in `expansion_terms`.
    pub expansion_term_rank: usize,
    /// The hit's rank in the term's BM25 retrieval.
    pub expansion_bm25_rank: usize,
    /// The full retrieved chunk row.
    pub hit: crate::retrieve::Hit,
}

/// A failure of the expansion path.
#[derive(Debug)]
pub enum ExpansionError {
    /// A retrieval call failed.
    Query(QueryError),
    /// `self.aliases[source.casefold()]` missed (`sag2.py:411` raises
    /// `KeyError`): the pattern matched text whose casefold is not a key.
    UnknownAlias(String),
    /// The index's dictionary failed while tokenising a query or seed.
    Analysis(AnalysisError),
}

impl std::fmt::Display for ExpansionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExpansionError::Query(error) => write!(formatter, "{error}"),
            ExpansionError::UnknownAlias(source) => write!(
                formatter,
                "alias pattern matched {source:?} but its casefold is not an alias key"
            ),
            ExpansionError::Analysis(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ExpansionError {}

impl From<QueryError> for ExpansionError {
    fn from(error: QueryError) -> Self {
        ExpansionError::Query(error)
    }
}

impl From<AnalysisError> for ExpansionError {
    fn from(error: AnalysisError) -> Self {
        ExpansionError::Analysis(error)
    }
}

/// `sag2.py:585-663`'s "the candidate is already in the query" test.
///
/// [`Profile::Sag2ZhV1`] keeps the certified rule verbatim: the candidate is
/// skipped when *every* token of it occurs somewhere in the query's token set.
///
/// A word-level [`Profile::Multilingual`] compares the term's token run
/// instead: a one-token term is skipped when that word occurs anywhere in the
/// query, and a multi-token term (a name phrase, or a word-level run of a
/// language whose tokens are characters) only when the whole run occurs
/// contiguously in the query's token sequence.  That is what keeps a word-level
/// candidate out of the character-subset dead end: a word that merely shares
/// characters with a query word survives, while the query word itself does not.
/// An empty tokenisation is skipped: it can never match the stored stream.
fn term_in_query(
    profile: Profile,
    term_tokens: &[String],
    query_tokens: &[String],
    query_set: &BTreeSet<String>,
) -> bool {
    match profile {
        Profile::Sag2ZhV1 => term_tokens.iter().all(|word| query_set.contains(word)),
        Profile::Multilingual { .. } => match term_tokens {
            [] => true,
            [word] => query_set.contains(word),
            tokens => query_tokens
                .windows(tokens.len())
                .any(|window| window == tokens),
        },
    }
}

fn is_letter_or_number(character: char) -> bool {
    let cp = character as u32;
    sag2_core::is_letter(cp) || sag2_core::is_number(cp)
}

/// `sag2.py:314-326`'s `name_pattern`, matched without a regex engine.
///
/// `(?<![\p{L}\p{N}])(?:alias1|alias2|…)(?![\p{L}\p{N}])`, `IGNORECASE`, with
/// the alternatives sorted by `(-len(value), value)`.  Python's alternation is
/// ordered, so the sort is what makes the longest alias win.
///
/// `IGNORECASE` alone is the `regex` module's default (V0) mode, i.e. *simple*
/// case folding: one pattern character matches one input character, and
/// `FULLCASE` is not set, so `ß`, `ẞ` and `ﬁ` never satisfy `ss`/`fi`
/// (measured through the reference's own `repair_names`).  One character at a
/// time is therefore the right fold unit.
///
/// The two sides still disagree, in one direction only, where `regex`'s folding
/// table equates a key character with an input character that `str.casefold`
/// does not.  Measured in the reference's pinned environment — CPython 3.12.13,
/// `regex` 2026.9.29 (`SAG-Benchmark/sag2/requirements.txt` pins that version
/// and `pyproject.toml` requires Python `>=3.11`), `DEFAULT_VERSION` V0 — the
/// reference relates 158 ordered (79 unordered) such pairs, and the port matches
/// none of them; there is no reverse pair.  Six involve a multi-character
/// `casefold`: `İ`↔`i` (U+0130/U+0069, both directions) and `ß`/`ẞ`↔U+1DF95
/// (U+00DF/U+1E9E/U+1DF95, both directions), where `str.casefold` expands
/// `ß`/`ẞ` to `ss` and leaves U+1DF95 unchanged.  The other 152 are one-to-one:
/// 150 relate two code points that this port's Unicode 15.0 `casefold` folds to
/// themselves, and 2 are the Turkic `I`↔`ı` pair.  These figures are
/// version-specific: `regex.VERSION1` includes `FULLCASE`, and
/// `regex.DEFAULT_VERSION` is a mutable module global, so a library bump or a
/// `VERSION1` default would change the folding mode and the set.
///
/// Such a match cannot substitute a *different* target: `sag2.py:411` looks the
/// run up as `aliases[source.casefold()]`, and the run's casefold differs from
/// the matched key at exactly that character, so the reference raises
/// `KeyError` while this port reports no match there and leaves the text
/// unchanged.  One overlap can still differ: with aliases that overlap, the
/// reference's longest-first alternation can match a longer run and then miss
/// its casefold (`"Ƛ-z "` with keys `ƛ-z` and `Ƛ` raises `KeyError: 'Ƛ-z'`),
/// while this port matches the shorter literal alias `Ƛ` and substitutes it.
/// That is the substitution any overlapping alias map already implies; emulating
/// the reference would mean embedding a second, version-dependent folding table
/// whose only added outcome is that error — so the divergence is recorded rather
/// than implemented.
pub(crate) struct NamePattern {
    /// Each alias as its per-character `str.casefold()` sequence.
    aliases: Vec<Vec<String>>,
}

/// `self.aliases[source.casefold()]` (`sag2.py:411`): the one alias lookup, and
/// the only source of [`ExpansionError::UnknownAlias`].
///
/// Split out from [`CorpusIndex::replacement`] so the miss is testable without a
/// session: the reference raises `KeyError` here even when the pattern matched
/// the exact spelling, and the replacement path must report the same condition
/// as an error rather than a silent no-op.
fn alias_target<'a>(
    aliases: &'a BTreeMap<String, String>,
    source: &str,
) -> Result<&'a str, ExpansionError> {
    aliases
        .get(&sag2_core::casefold(source))
        .map(String::as_str)
        .ok_or_else(|| ExpansionError::UnknownAlias(source.to_owned()))
}

impl NamePattern {
    /// `None` when the corpus has no aliases (`self.name_pattern is None`).
    pub(crate) fn compile(aliases: &BTreeMap<String, String>) -> Option<Self> {
        if aliases.is_empty() {
            return None;
        }
        let mut keys: Vec<&String> = aliases.keys().collect();
        keys.sort_by(|left, right| {
            right
                .chars()
                .count()
                .cmp(&left.chars().count())
                .then_with(|| left.cmp(right))
        });
        Some(NamePattern {
            aliases: keys
                .into_iter()
                .map(|key| {
                    key.chars()
                        .map(|character| sag2_core::casefold(&character.to_string()))
                        .collect()
                })
                .collect(),
        })
    }

    /// The length in characters of the match starting at `start`, if any.
    ///
    /// The left lookbehind is checked once per position (it sits outside the
    /// group); the right lookahead is checked per alternative, because a failed
    /// alternative lets Python try the next one at the same position.
    fn match_at(&self, characters: &[char], start: usize) -> Option<usize> {
        if start > 0 && is_letter_or_number(characters[start - 1]) {
            return None;
        }
        // One fold per input character per position, shared by every alias;
        // the vector grows only as far as the comparisons actually reach.
        let mut folded: Vec<String> = Vec::new();
        for alias in &self.aliases {
            if start + alias.len() > characters.len() {
                continue;
            }
            let mut matched = true;
            for (offset, expected) in alias.iter().enumerate() {
                if folded.len() <= offset {
                    folded.push(sag2_core::casefold(&characters[start + offset].to_string()));
                }
                if folded[offset] != *expected {
                    matched = false;
                    break;
                }
            }
            if !matched {
                continue;
            }
            let end = start + alias.len();
            if end == characters.len() || !is_letter_or_number(characters[end]) {
                return Some(alias.len());
            }
        }
        None
    }

    /// Whether any position starts an alias match.
    ///
    /// [`CorpusIndex::repair_names`] uses this to decide whether the repair can
    /// change the text at all: with no match it returns the input unchanged, so
    /// it needs no guarded snapshot; with a match every replacement probes the
    /// file through one.
    fn matches(&self, characters: &[char]) -> bool {
        (0..characters.len()).any(|start| self.match_at(characters, start).is_some())
    }
}

impl CorpusIndex {
    pub(crate) fn name_pattern(&self) -> Option<&NamePattern> {
        self.name_pattern
            .get_or_init(|| NamePattern::compile(&self.statistics.aliases))
            .as_ref()
    }

    /// `self.frequency(term)` (`sag2.py:582-591`), memoised in the statistics
    /// map the reference mutates in place.
    ///
    /// The memo is checked **after** the pool's identity guard, not before:
    /// every entry is an open-time fact about the corpus this handle opened on,
    /// so serving it ahead of the guard is exactly the mixed state the guard
    /// exists to prevent (a term of corpus A answered `Ok` from the memo while
    /// the file held corpus B).  The guard is one snapshot for the whole call;
    /// a memo hit adds no SQL, and the burst callers below share one guard
    /// across their probes.
    pub fn frequency(&self, term: &str) -> Result<i64, QueryError> {
        let mut session = self.pool.session()?;
        self.frequency_in(&mut session, term)
    }

    /// [`frequency`](Self::frequency) inside an already-guarded snapshot.
    fn frequency_in(&self, session: &mut Session<'_>, term: &str) -> Result<i64, QueryError> {
        if let Some(count) = self
            .frequencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(term)
        {
            return Ok(*count);
        }
        let count = session.frequency(term)?;
        self.frequencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(term.to_owned(), count);
        Ok(count)
    }

    /// `self.has_match(expression, excluded)` (`sag2.py:444-452`).
    pub fn has_match(
        &self,
        expression: &str,
        excluded: &BTreeSet<i64>,
    ) -> Result<bool, QueryError> {
        let excluded_json = compact_json(&Value::Array(
            excluded.iter().copied().map(Value::Int).collect(),
        ));
        self.pool
            .session()?
            .has_match(expression, &excluded_json, None)
    }

    /// `self.repair_names(text, excluded)` (`sag2.py:403-421`).
    ///
    /// The three reference rules are kept verbatim: an alias is looked up by
    /// `str.casefold()`; a match whose tokenised form is present in the corpus
    /// is returned unchanged; and the target only replaces the source when the
    /// target's own tokenised form is present.
    ///
    /// The alias pattern is compiled from the statistics loaded at open and
    /// never rebuilt.  It can only change the output when a name actually
    /// matches, and every replacement probes the file (`has_match`) — so the
    /// guarded snapshot is opened at the first match.  A query with no alias
    /// returns its input unchanged without a snapshot (nothing corpus-derived is
    /// served), while a match is decided entirely inside one.
    pub fn repair_names(
        &self,
        text: &str,
        excluded: &BTreeSet<i64>,
    ) -> Result<String, ExpansionError> {
        let Some(pattern) = self.name_pattern() else {
            return Ok(text.to_owned());
        };
        let characters: Vec<char> = text.chars().collect();
        if !pattern.matches(&characters) {
            return Ok(text.to_owned());
        }
        let mut session = self.pool.session()?;
        self.repair_names_in(&mut session, text, excluded, None)
    }

    fn repair_names_in(
        &self,
        session: &mut Session<'_>,
        text: &str,
        excluded: &BTreeSet<i64>,
        scope_json: Option<&str>,
    ) -> Result<String, ExpansionError> {
        let Some(pattern) = self.name_pattern() else {
            return Ok(text.to_owned());
        };
        let characters: Vec<char> = text.chars().collect();
        let mut offsets: Vec<usize> = text.char_indices().map(|(offset, _)| offset).collect();
        offsets.push(text.len());
        let mut repaired = String::with_capacity(text.len());
        let mut cursor = 0;
        let mut index = 0;
        while index < characters.len() {
            let Some(length) = pattern.match_at(&characters, index) else {
                index += 1;
                continue;
            };
            let end = index + length;
            let source = &text[offsets[index]..offsets[end]];
            repaired.push_str(&text[cursor..offsets[index]]);
            repaired.push_str(&self.replacement(session, source, excluded, scope_json)?);
            cursor = offsets[end];
            index = end;
        }
        repaired.push_str(&text[cursor..]);
        Ok(repaired)
    }

    /// The `replace` callback of `sag2.py:405-416`.
    fn replacement(
        &self,
        session: &mut Session<'_>,
        source: &str,
        excluded: &BTreeSet<i64>,
        scope_json: Option<&str>,
    ) -> Result<String, ExpansionError> {
        if self.has_match_in(
            session,
            &quote_term(&tokenized_phrase(self, source)?),
            excluded,
            scope_json,
        )? {
            return Ok(source.to_owned());
        }
        let target = alias_target(&self.statistics.aliases, source)?;
        if self.has_match_in(
            session,
            &quote_term(&tokenized_phrase(self, target)?),
            excluded,
            scope_json,
        )? {
            Ok(target.to_owned())
        } else {
            Ok(source.to_owned())
        }
    }

    /// [`has_match`](Self::has_match) inside an already-guarded snapshot.
    fn has_match_in(
        &self,
        session: &mut Session<'_>,
        expression: &str,
        excluded: &BTreeSet<i64>,
        scope_json: Option<&str>,
    ) -> Result<bool, QueryError> {
        let excluded_json = compact_json(&Value::Array(
            excluded.iter().copied().map(Value::Int).collect(),
        ));
        session.has_match(expression, &excluded_json, scope_json)
    }

    /// `sag2.py:420-421`: `match_query(self.repair_names(query, set()))`.
    pub fn match_query(&self, query: &str) -> Result<String, ExpansionError> {
        self.match_query_with(QueryMode::Lexical, query)
    }

    /// [`match_query`](Self::match_query) with an explicit [`QueryMode`].
    ///
    /// The query is tokenised with the profile this index was opened with
    /// ([`CorpusIndex::profile`]), so the query stream and the stored stream
    /// always come from the same pipeline.
    pub fn match_query_with(&self, mode: QueryMode, query: &str) -> Result<String, ExpansionError> {
        let repaired = self.repair_names(query, &BTreeSet::new())?;
        Ok(sag2_core::match_query_with_segmenter(
            mode,
            self.profile(),
            self.dictionary.as_deref(),
            &repaired,
        )?)
    }

    /// `sag2.py:585-663` `expansion_terms`.
    ///
    /// Candidates are the seed sentences' words and name phrases, tokenised by
    /// the index's own pipeline; no character n-gram candidates are generated,
    /// so a word-level profile is not diluted with 2/3-token windows of its
    /// seeds.  The "already in the query" filter is per profile (the
    /// module-private `term_in_query`) and the reference profile's rule is
    /// byte-identical to `sag2.py:585-663`.
    ///
    /// One guarded snapshot covers the whole call, including the memo filter
    /// and every `frequency` probe: the statistics this function scores with
    /// and the counts it probes must describe the same corpus, and the probes
    /// cost one epoch sample for the burst rather than one each.  A call that
    /// only reads the memo is still guarded — it returns corpus-derived terms.
    pub fn expansion_terms(
        &self,
        query: &str,
        seeds: &[Seed],
        limit: usize,
    ) -> Result<Vec<ExpansionTerm>, ExpansionError> {
        let mut session = self.pool.session()?;
        let sentences: Vec<Vec<&str>> = seeds
            .iter()
            .map(|seed| names::sentences(&seed.content))
            .collect();

        // `unknown`: every word and name phrase of every seed sentence that the
        // cached statistics do not already know (`sag2.py:586-596`).
        let mut unknown: BTreeSet<String> = BTreeSet::new();
        for texts in &sentences {
            for text in texts {
                let text: &str = text;
                for word in self.tokenize(text)?.iter() {
                    unknown.insert(word.clone());
                }
                for range in names::names(text) {
                    unknown.insert(tokenized_phrase(self, &text[range])?);
                }
            }
        }
        {
            let frequencies = self
                .frequencies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            unknown.retain(|term| !frequencies.contains_key(term));
        }
        if unknown.len() > 1 {
            let terms: Vec<String> = unknown.into_iter().collect();
            // Independent counts; the merge below is a `BTreeMap`, so only the
            // set is observable.  The probes stay serial: design §D2's
            // amendment records the measured sweep where dispatching them cost
            // more than the spawn.
            let mut counts: Vec<i64> = Vec::with_capacity(terms.len());
            for term in &terms {
                counts.push(self.frequency_in(&mut session, term)?);
            }
            let mut frequencies = self
                .frequencies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for (term, count) in terms.into_iter().zip(counts) {
                frequencies.insert(term, count);
            }
        }

        let query_tokens = self.tokenize(query)?;
        let original: BTreeSet<String> = query_tokens.iter().cloned().collect();
        // `max([0, *(seed["jev_score"] ...)])`.
        let max_score = seeds
            .iter()
            .map(|seed| seed.jev_score)
            .fold(0.0_f64, f64::max);

        // `ranked`: insertion-ordered, replaced in place by a higher score.
        let mut ranked: Vec<ExpansionTerm> = Vec::new();
        let mut positions: BTreeMap<String, usize> = BTreeMap::new();
        for (seed, texts) in seeds.iter().zip(&sentences) {
            let mut parsed: Vec<Sentence> = Vec::with_capacity(texts.len());
            let mut names_by_term: BTreeMap<String, String> = BTreeMap::new();
            for text in texts {
                let text: &str = text;
                let mut ungrouped = String::new();
                let mut end = 0;
                let mut sentence_names = Vec::new();
                for range in names::names(text) {
                    let term = tokenized_phrase(self, &text[range.clone()])?;
                    names_by_term
                        .entry(term.clone())
                        .or_insert_with(|| text[range.clone()].to_owned());
                    sentence_names.push(term);
                    ungrouped.push_str(&text[end..range.start]);
                    ungrouped.push(' ');
                    end = range.end;
                }
                let mut words = self
                    .tokenize(&format!("{ungrouped}{}", &text[end..]))?
                    .to_vec();
                words.extend(sentence_names);
                parsed.push(Sentence {
                    text: text.to_owned(),
                    words,
                });
            }

            // `Counter` over the sentences, in first-appearance order.
            let mut counts: Vec<(String, i64)> = Vec::new();
            let mut count_positions: BTreeMap<String, usize> = BTreeMap::new();
            for sentence in &parsed {
                for word in &sentence.words {
                    match count_positions.get(word) {
                        Some(&position) => counts[position].1 += 1,
                        None => {
                            count_positions.insert(word.clone(), counts.len());
                            counts.push((word.clone(), 1));
                        }
                    }
                }
            }

            // `context_scores`: max of the naive per-sentence context.
            let mut context_scores: BTreeMap<String, f64> = BTreeMap::new();
            for sentence in &parsed {
                let mut context = 0.0_f64;
                let mut visited: BTreeSet<String> = BTreeSet::new();
                for term in self.tokenize(&sentence.text)?.iter() {
                    if !visited.insert(term.clone()) {
                        continue;
                    }
                    if !original.contains(term) {
                        continue;
                    }
                    let frequency = self.frequency_in(&mut session, term)?;
                    let ratio = (self.statistics.total - frequency) as f64 + 0.5;
                    context += (1.0 + ratio / (frequency as f64 + 0.5)).ln();
                }
                for word in &sentence.words {
                    let score = context_scores.entry(word.clone()).or_insert(0.0);
                    if context > *score {
                        *score = context;
                    }
                }
            }

            let weight = 0.5
                + 0.5
                    * if max_score > 0.0 {
                        seed.jev_score / max_score
                    } else {
                        0.0
                    };
            for (term, term_frequency) in &counts {
                let document_frequency = self.frequency_in(&mut session, term)?;
                let term_tokens = self.tokenize(term)?;
                if term_in_query(
                    self.profile(),
                    term_tokens.as_slice(),
                    query_tokens.as_slice(),
                    &original,
                ) || document_frequency == 0
                {
                    continue;
                }
                let context = *context_scores
                    .get(term)
                    .expect("every counted word has a context score");
                let top = (self.statistics.total - document_frequency) as f64 + 0.5;
                let idf = (1.0 + top / (document_frequency as f64 + 0.5)).ln();
                let unweighted = (1.0 + (*term_frequency as f64).ln()) * idf * (1.0 + context);
                let score = unweighted * weight;
                let record = ExpansionTerm {
                    term: term.clone(),
                    score,
                    unweighted_score: unweighted,
                    seed_weight: weight,
                    seed_jev_score: seed.jev_score,
                    idf,
                    term_frequency: *term_frequency,
                    document_frequency,
                    query_context_score: context,
                    seed_document_id: seed.document_id,
                    kind: if names_by_term.contains_key(term) {
                        ExpansionKind::NamePhrase
                    } else {
                        ExpansionKind::Word
                    },
                    name: names_by_term.get(term).cloned(),
                };
                match positions.get(term) {
                    Some(&position) => {
                        if score > ranked[position].score {
                            ranked[position] = record;
                        }
                    }
                    None => {
                        positions.insert(term.clone(), ranked.len());
                        ranked.push(record);
                    }
                }
            }
        }

        // `sorted(..., key=(-score, COLLATOR.sort_key(term)))`, stable.
        let mut decorated: Vec<(ExpansionTerm, Vec<u32>)> = ranked
            .into_iter()
            .map(|term| {
                let key = sag2_core::sort_key(&term.term);
                (term, key)
            })
            .collect();
        decorated.sort_by(|(left, left_key), (right, right_key)| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| left_key.cmp(right_key))
        });
        decorated.truncate(limit);
        Ok(decorated.into_iter().map(|(term, _)| term).collect())
    }

    /// `sag2.py:665-754` `retrieve_expansion`.
    ///
    /// One guarded snapshot covers the whole hop: every per-term `has_match`,
    /// the alias repair and the per-term ranking reads happen inside the
    /// transcript the identity was verified in, and the burst costs one epoch
    /// sample instead of one per statement.
    pub fn retrieve_expansion(
        &self,
        expression: &str,
        terms: &[ExpansionTerm],
        excluded: &BTreeSet<i64>,
        limit: usize,
    ) -> Result<(Vec<ExpansionHit>, Vec<ExpansionQuery>), ExpansionError> {
        self.retrieve_expansion_scoped(expression, terms, excluded, limit, None)
    }

    /// [`retrieve_expansion`](Self::retrieve_expansion) restricted to `scope`.
    ///
    /// Every per-term `has_match` probe and the name repair run inside the same
    /// snapshot and carry the same scope, so one hop cannot select a document
    /// the caller's scope excluded (`all_hops_keep_scope` intent, `S5-7`).
    /// Scores are unchanged: the statistics blob stays corpus-wide, so a
    /// scoped hit carries exactly its unscoped `sag_bm25` value.
    pub fn retrieve_expansion_scoped(
        &self,
        expression: &str,
        terms: &[ExpansionTerm],
        excluded: &BTreeSet<i64>,
        limit: usize,
        scope: Option<&[i64]>,
    ) -> Result<(Vec<ExpansionHit>, Vec<ExpansionQuery>), ExpansionError> {
        let (scope_ids, scope_json) = match scope {
            Some(ids) => {
                let (ids, json) = crate::scope::canonical(ids);
                (Some(ids), Some(json))
            }
            None => (None, None),
        };
        let scope_json = scope_json.as_deref();
        let mut session = self.pool.session()?;
        // `sag2.py:666-690`: repair and title grounding, on copies.
        let mut resolved: Vec<ExpansionTerm> = Vec::with_capacity(terms.len());
        for item in terms {
            let mut term = item.clone();
            let original = item.name.clone().unwrap_or_else(|| item.term.clone());
            if !self.has_match_in(&mut session, &quote_term(&term.term), excluded, scope_json)? {
                let repaired =
                    self.repair_names_in(&mut session, &original, excluded, scope_json)?;
                if repaired != original {
                    term.term = tokenized_phrase(self, &repaired)?;
                }
            }
            if term.kind == ExpansionKind::NamePhrase
                && !self.has_match_in(
                    &mut session,
                    &quote_term(&term.term),
                    excluded,
                    scope_json,
                )?
            {
                let words: Vec<String> = term.term.split_whitespace().map(str::to_owned).collect();
                let mut matches: Vec<Vec<String>> = Vec::new();
                for start in 0..words.len() {
                    for end in (start + 2)..=words.len() {
                        let candidate = words[start..end].to_vec();
                        if self.statistics.title_phrases.contains(&candidate) {
                            matches.push(candidate);
                        }
                    }
                }
                if let Some(grounded) = matches.into_iter().min_by(|left, right| {
                    right.len().cmp(&left.len()).then_with(|| left.cmp(right))
                }) {
                    let grounded = grounded.join(" ");
                    if self.has_match_in(
                        &mut session,
                        &quote_term(&grounded),
                        excluded,
                        scope_json,
                    )? {
                        term.term = grounded;
                    }
                }
            }
            resolved.push(term);
        }

        let ranking = format!(
            "{} OR ({expression})",
            resolved
                .iter()
                .map(|term| quote_term(&term.term))
                .collect::<Vec<_>>()
                .join(" OR ")
        );
        // One request per hop: the expression, the excluded ids, the scope and
        // the limit are identical for every term, so they are built once and
        // every per-term cache key is a set of `Arc` bumps.  The first per-term
        // retrieval computes the hop's stats blob inside its own snapshot and
        // every later term finds it, so the count is one per
        // `(expression, generation)` without a separate priming hop.
        let request = RankRequest::new(&ranking, excluded, limit);
        let request = match scope_ids.as_deref() {
            Some(ids) => request.with_scope(ids),
            None => request,
        };
        // `sag2.py:699-710`: one list per term, in term order.  Each list is
        // ranking-only (`id`, `document_id`, `score`); the rows the interleave
        // keeps are materialised once, below.  The loop stays serial: design
        // §D2's amendment records the measured sweep where no parallel
        // threshold kept both corpora non-regressing.
        let mut lists: Vec<Vec<RankedRow>> = Vec::with_capacity(resolved.len());
        for term in &resolved {
            lists.push(session.retrieve_rows(&request, Some(&term.term))?);
        }
        let mut queries: Vec<ExpansionQuery> = resolved
            .iter()
            .enumerate()
            .map(|(position, term)| ExpansionQuery {
                term: term.term.clone(),
                term_rank: position + 1,
                kind: term.kind,
                match_expression: quote_term(&term.term),
                ranking_expression: ranking.clone(),
                retrieved_count: lists[position].len(),
                selected: Vec::new(),
            })
            .collect();

        // `sag2.py:734-753`: round-robin by rank, then by term.  The
        // interleave only needs ids, so it records the survivors first.  Rank
        // `r` reads `rows[r]` from every list, so no list has an entry past its
        // own length: bounding the walk by the longest list is the same
        // selection with no empty rounds, and it keeps a caller-supplied limit
        // (up to `usize::MAX`) from spinning over ranks that cannot exist.
        let longest = lists.iter().map(Vec::len).max().unwrap_or(0);
        let mut selected: Vec<(usize, usize, RankedRow)> = Vec::new();
        let mut seen: BTreeSet<i64> = BTreeSet::new();
        let mut done = false;
        for rank in 0..limit.min(longest) {
            for (position, rows) in lists.iter().enumerate() {
                if done {
                    break;
                }
                let Some(row) = rows.get(rank) else {
                    continue;
                };
                if !seen.insert(row.id) {
                    continue;
                }
                selected.push((position, rank, *row));
                if selected.len() == limit {
                    done = true;
                }
            }
            if done {
                break;
            }
        }

        let ranked: Vec<(i64, f64)> = selected
            .iter()
            .map(|(_, _, row)| (row.id, row.score))
            .collect();
        let materialised = session.materialize(&ranked)?;
        let mut hits: Vec<ExpansionHit> = Vec::with_capacity(materialised.len());
        for ((position, rank, row), hit) in selected.into_iter().zip(materialised) {
            queries[position].selected.push(Selected {
                document_id: row.document_id,
                bm25_rank: rank + 1,
                bm25_score: row.score,
            });
            // `id` and `document_id` come from the materialised row, not from
            // `row`: the ranking read and this body read are separate
            // statements, so a concurrent rebuild could otherwise pair a
            // rank-time document id with a body from a later snapshot.
            hits.push(ExpansionHit {
                id: hit.id,
                document_id: hit.document_id,
                score: row.score,
                expansion_term: resolved[position].term.clone(),
                expansion_term_rank: position + 1,
                expansion_bm25_rank: rank + 1,
                hit,
            });
        }
        Ok((hits, queries))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::term_in_query;
    use sag2_core::{Language, Profile};

    fn tokens(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn the_multilingual_filter_compares_token_runs() {
        let query_tokens = tokens(&["alice", "paul", "bridge"]);
        let query_set: BTreeSet<String> = query_tokens.iter().cloned().collect();
        let word_level = Profile::Multilingual {
            language: Language::Th,
        };

        // A one-token term is skipped exactly when that word is in the query.
        assert!(term_in_query(
            word_level,
            &tokens(&["bridge"]),
            &query_tokens,
            &query_set
        ));
        assert!(!term_in_query(
            word_level,
            &tokens(&["harbour"]),
            &query_tokens,
            &query_set
        ));

        // A multi-token term is skipped only when the whole run is contiguous.
        assert!(term_in_query(
            word_level,
            &tokens(&["alice", "paul"]),
            &query_tokens,
            &query_set
        ));
        assert!(!term_in_query(
            word_level,
            &tokens(&["paul", "alice"]),
            &query_tokens,
            &query_set
        ));
        // Every token is in the query set but they are not one run: the old
        // character-subset rule would have dropped this candidate.
        assert!(!term_in_query(
            word_level,
            &tokens(&["alice", "bridge"]),
            &query_tokens,
            &query_set
        ));
        // A run longer than the query cannot match.
        assert!(!term_in_query(
            word_level,
            &tokens(&["alice", "paul", "bridge", "harbour"]),
            &query_tokens,
            &query_set
        ));
        // An empty tokenisation is skipped instead of panicking on `windows(0)`.
        let empty: [String; 0] = [];
        assert!(term_in_query(word_level, &empty, &query_tokens, &query_set));
    }

    #[test]
    fn the_reference_filter_keeps_the_certified_token_set_rule() {
        let query_tokens = tokens(&["alice", "paul", "bridge"]);
        let query_set: BTreeSet<String> = query_tokens.iter().cloned().collect();
        // The reference rule is a subset test: a scattered pair still skips.
        assert!(term_in_query(
            Profile::Sag2ZhV1,
            &tokens(&["alice", "bridge"]),
            &query_tokens,
            &query_set
        ));
        assert!(term_in_query(
            Profile::Sag2ZhV1,
            &tokens(&["bridge"]),
            &query_tokens,
            &query_set
        ));
        assert!(!term_in_query(
            Profile::Sag2ZhV1,
            &tokens(&["alice", "harbour"]),
            &query_tokens,
            &query_set
        ));
    }

    /// The reference's own answers for the aliases that expose case folding.
    ///
    /// `(text, alias key, match length)`; each expected value is what the
    /// reference `CorpusIndex.repair_names` (`sag2.py:403-421`) decided when
    /// driven through the pattern of `sag2.py:314-326` (`IGNORECASE` only,
    /// default V0).  Measured in the reference's pinned environment — CPython
    /// 3.12.13, `regex` 2026.9.29 (the pin in
    /// `SAG-Benchmark/sag2/requirements.txt`; `pyproject.toml` requires Python
    /// `>=3.11`) — and the same eight answers come out under the older CPython
    /// 3.10.18 / `regex` 2026.9.3.  The two `has_match` probes were stubbed —
    /// the question here is where and how long the pattern matches, not what a
    /// corpus contains.  The *divergence set* is version-specific (158 ordered
    /// pairs under the pin, 114 under 2026.9.3; see the `NamePattern` comment).
    /// A leading or trailing letter or number blocks the match, which is why
    /// every case is asked at offset 0 of its whole run.
    #[test]
    fn the_name_pattern_folds_exactly_like_the_reference_pattern() {
        use super::NamePattern;

        let pairs: &[(&str, &str, Option<usize>)] = &[
            // Accents are not folded by `IGNORECASE`: the alias map exists for that.
            ("münchen", "munchen", None),
            ("MÜNCHEN", "munchen", None),
            // Multi-character folds: `FULLCASE` is off in V0, so one source
            // character never satisfies two key characters.
            ("straße", "strasse", None),
            ("STRAẞE", "strasse", None),
            ("ﬁle", "file", None),
            // The Turkic dotted capital: `regex`'s table equates it with `i`,
            // `str.casefold` expands it to `i` + U+0307; the reference then
            // raises `KeyError` out of `aliases[source.casefold()]`, so the
            // documented behaviour is "no match", not a substitution.
            ("İstanbul", "istanbul", None),
            // Single-character folding, case included, is the positive control.
            ("MÜNCHEN", "münchen", Some(7)),
            // The mirrored direction of the `ß` pair.  The key cannot come from
            // the reference's alias construction ("Straße".casefold() would have
            // made it `strasse`), and both sides reject it: the fourth text
            // character is `s`, the fourth key unit is `casefold("ß") = "ss"`.
            ("strasse", "straße", None),
        ];
        for (text, key, expected) in pairs {
            let mut aliases: std::collections::BTreeMap<String, String> =
                std::collections::BTreeMap::new();
            aliases.insert((*key).to_owned(), (*text).to_owned());
            let pattern = NamePattern::compile(&aliases).expect("one alias");
            let characters: Vec<char> = text.chars().collect();
            assert_eq!(
                pattern.match_at(&characters, 0),
                *expected,
                "text {text:?} against key {key:?}"
            );
        }
    }

    /// `(?<![\p{L}\p{N}])` / `(?![\p{L}\p{N}])`: a run inside a word is not a name.
    #[test]
    fn the_name_pattern_keeps_the_reference_word_boundaries() {
        use super::NamePattern;

        let mut aliases: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        aliases.insert("münchen".to_owned(), "München".to_owned());
        let pattern = NamePattern::compile(&aliases).expect("one alias");

        let at = |text: &str| {
            let characters: Vec<char> = text.chars().collect();
            (0..characters.len()).find_map(|start| pattern.match_at(&characters, start))
        };
        assert_eq!(at("MÜNCHEN"), Some(7));
        // A letter or number on either side makes it a different word.
        assert_eq!(at("xMÜNCHEN"), None);
        assert_eq!(at("MÜNCHENx"), None);
        assert_eq!(at("3MÜNCHEN"), None);
        // Punctuation is a boundary, as in the reference's lookarounds.
        assert_eq!(at("MÜNCHEN-Hafen"), Some(7));
        assert_eq!(at("aus München,"), Some(7));
    }

    /// An exact spelling always matches, including keys that are not their own
    /// casefold.
    ///
    /// Keys are `fold_latin_accents(NFKC(title).casefold())` (`build.rs:757-770`).
    /// Recomposing a decomposed sequence can produce a character whose
    /// `casefold` is again a sequence (`ΐ`, `ΰ`, …), and the reference then
    /// raises `KeyError` out of `aliases[source.casefold()]` (`sag2.py:411`) even
    /// for the exact spelling; `replacement` misses the same lookup and reports
    /// `ExpansionError::UnknownAlias`
    /// (`a_run_that_is_not_its_own_casefold_reports_unknown_alias`).
    #[test]
    fn an_exact_spelling_always_matches_its_alias() {
        use super::NamePattern;

        for key in ["München", "strasse", "istanbul", "ΐ"] {
            let mut aliases: std::collections::BTreeMap<String, String> =
                std::collections::BTreeMap::new();
            aliases.insert(key.to_owned(), key.to_owned());
            let pattern = NamePattern::compile(&aliases).expect("one alias");
            let characters: Vec<char> = key.chars().collect();
            assert_eq!(
                pattern.match_at(&characters, 0),
                Some(characters.len()),
                "key {key:?}"
            );
        }

        // `ΐ` is the key that is not its own casefold: the alias lookup uses the
        // expanded form, which no compiled key holds.
        assert_eq!(sag2_core::casefold("ΐ"), "ι\u{308}\u{301}");
    }

    /// `compile` sorts by `(-chars().count(), value)`, so the longest alias wins
    /// even when a shorter alias is a literal prefix whose own right boundary
    /// would pass.  With aliases `new` and `new york` on `"new york"`,
    /// longest-first matches 8 characters; shortest-first would stop at `new`
    /// (the space is a boundary) and return 3.
    #[test]
    fn the_name_pattern_tries_the_longest_alias_first() {
        use super::NamePattern;

        let characters: Vec<char> = "new york".chars().collect();
        let mut aliases = std::collections::BTreeMap::new();
        aliases.insert("new".to_owned(), "«New»".to_owned());
        aliases.insert("new york".to_owned(), "«New York»".to_owned());
        let pattern = NamePattern::compile(&aliases).expect("two aliases");
        assert_eq!(pattern.match_at(&characters, 0), Some(8));

        // The prefix alone does pass the right lookahead at the space, so only
        // the sort order can produce the longer match above.
        let mut prefix_only = std::collections::BTreeMap::new();
        prefix_only.insert("new".to_owned(), "«New»".to_owned());
        let pattern = NamePattern::compile(&prefix_only).expect("one alias");
        assert_eq!(pattern.match_at(&characters, 0), Some(3));
    }

    /// Overlapping aliases are the one case where the port's per-character fold
    /// can substitute where the reference raises.
    ///
    /// Reference, measured under CPython 3.12.13 / `regex` 2026.9.29 with keys
    /// `{"ƛ-z": "«LONG»", "Ƛ": "«SHORT»"}` and text `"Ƛ-z "`: the longest-first
    /// alternation matches `"Ƛ-z"` (its `ƛ` alternative folds onto `Ƛ` in the
    /// newer table), then `aliases[source.casefold()]` raises
    /// `KeyError: 'Ƛ-z'`.  The port's `ƛ-z` alias does not fold (`ƛ` folds to
    /// itself in the port's table), so it matches the shorter literal alias
    /// `Ƛ`, whose casefold is itself a key, and `replacement` substitutes
    /// `«SHORT»`.
    #[test]
    fn an_overlapping_alias_map_can_substitute_where_the_reference_raises() {
        use super::{alias_target, ExpansionError, NamePattern};

        let mut aliases = std::collections::BTreeMap::new();
        aliases.insert("ƛ-z".to_owned(), "«LONG»".to_owned());
        aliases.insert("Ƛ".to_owned(), "«SHORT»".to_owned());
        let pattern = NamePattern::compile(&aliases).expect("two aliases");
        let characters: Vec<char> = "Ƛ-z ".chars().collect();

        // The port matches the one-character literal alias, not `ƛ-z`.
        assert_eq!(pattern.match_at(&characters, 0), Some(1));
        // The matched run resolves through its own casefold, as `replacement`
        // does after its probe.
        assert_eq!(alias_target(&aliases, "Ƛ").unwrap(), "«SHORT»");
        // The reference's longer match has no key; it reaches `KeyError`.
        assert!(matches!(
            alias_target(&aliases, "Ƛ-z"),
            Err(ExpansionError::UnknownAlias(source)) if source == "Ƛ-z"
        ));

        // Without the overlap the port does not match this input at all.
        let mut long_only = std::collections::BTreeMap::new();
        long_only.insert("ƛ-z".to_owned(), "«LONG»".to_owned());
        let pattern = NamePattern::compile(&long_only).expect("one alias");
        assert_eq!(pattern.match_at(&characters, 0), None);
    }

    /// The lookup that reports [`ExpansionError::UnknownAlias`] misses whenever
    /// the matched run is not its own casefold — even on the exact spelling.
    #[test]
    fn a_run_that_is_not_its_own_casefold_reports_unknown_alias() {
        use super::{alias_target, ExpansionError};

        let mut aliases = std::collections::BTreeMap::new();
        aliases.insert("ΐ".to_owned(), "«ΐ»".to_owned());
        // Lookup keys are casefolded; `casefold("ΐ")` expands to `ι` plus two
        // combining marks, which is not the key `ΐ` (`sag2.py:411` raises
        // `KeyError` here).
        assert_eq!(sag2_core::casefold("ΐ"), "ι\u{308}\u{301}");
        assert!(matches!(
            alias_target(&aliases, "ΐ"),
            Err(ExpansionError::UnknownAlias(source)) if source == "ΐ"
        ));

        // A key that is its own casefold resolves, including a case pair.
        let mut aliases = std::collections::BTreeMap::new();
        aliases.insert("münchen".to_owned(), "«München»".to_owned());
        assert_eq!(alias_target(&aliases, "MÜNCHEN").unwrap(), "«München»");
    }
}
