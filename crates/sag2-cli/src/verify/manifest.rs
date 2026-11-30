//! The golden manifest and the record types it carries.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::gate_c::SearchSpec;

/// Generator version this verifier understands.
pub(super) const GENERATOR_VERSION: &str = "0.8.3";

/// Minimum interpreter the goldens may come from (design §11 divergence D5).
pub(super) const REQUIRED_PYTHON: (u64, u64) = (3, 12);

#[derive(Deserialize)]
pub(super) struct Manifest {
    pub(super) generator_version: String,
    pub(super) python: String,
    pub(super) sqlite: String,
    pub(super) jieba: String,
    pub(super) pyuca: String,
    pub(super) unicode: String,
    pub(super) reference: ManifestReference,
    pub(super) files: Vec<ManifestFile>,
    pub(super) fixtures: Vec<ManifestFixture>,
    #[serde(default)]
    pub(super) tokenizer: Option<TokenizerSpec>,
    #[serde(default)]
    pub(super) ascii_runs: Option<AsciiRunsSpec>,
    #[serde(default)]
    pub(super) unicode_tables: BTreeMap<String, UnicodeTableSpec>,
    #[serde(default)]
    pub(super) unicode_sparse: BTreeMap<String, UnicodeSparseSpec>,
    #[serde(default)]
    pub(super) chunks: Option<ChunksSpec>,
    #[serde(default)]
    pub(super) index_expected: Option<IndexExpectedSpec>,
    #[serde(default)]
    pub(super) sortkeys: Option<SortkeysSpec>,
    #[serde(default)]
    pub(super) expansion: Option<ExpansionSpec>,
    #[serde(default)]
    pub(super) freq: Option<FreqSpec>,
    #[serde(default)]
    pub(super) search: Option<SearchSpec>,
}

/// Gate B's sort-key goldens (design §5.5).
#[derive(Deserialize)]
pub(super) struct SortkeysSpec {
    pub(super) vocab: SortkeysVocab,
    pub(super) codepoints: SortkeysCodepoints,
    pub(super) pairs: SortkeysPairs,
}

/// `sk_vocab.jsonl`: one term per line in code point order.
#[derive(Deserialize)]
pub(super) struct SortkeysVocab {
    pub(super) terms: usize,
}

/// `sk_cp.bin.gz`: `magic, u32 count`, then `len:u8 + weights:[u16le;len]`.
#[derive(Deserialize)]
pub(super) struct SortkeysCodepoints {
    pub(super) magic: String,
    pub(super) codepoints: usize,
    pub(super) max_weights: usize,
}

/// `sk_pairs.bin.gz`: `magic, u32 count`, then
/// `kind:u8 + a:u32le + b:u32le + expected:i8`.
#[derive(Deserialize)]
pub(super) struct SortkeysPairs {
    pub(super) magic: String,
    pub(super) pairs: usize,
}

/// Gate D's chunk-golden document count (`chunks.jsonl`).
#[derive(Deserialize)]
pub(super) struct ChunksSpec {
    pub(super) documents: usize,
    pub(super) chunks: usize,
}

/// Gate D's `freq` section: rule 5's short-key table (design §4.1).
#[derive(Deserialize)]
pub(super) struct FreqSpec {
    /// Short positive `TOKENIZER.FREQ` keys (`freq_keys.txt.gz`).
    pub(super) keys: usize,
    /// `FREQ_MAX_CHARS` of the table generator.
    pub(super) max_chars: usize,
    /// `ANCHOR_EVERY` of the table generator.
    pub(super) anchor_every: usize,
    /// How many of those keys sit on an anchor position.
    pub(super) anchor_entries: usize,
    /// `freq_probes.jsonl` line count.
    pub(super) probes: usize,
    #[serde(default)]
    pub(super) corpus_probes: Option<usize>,
}

/// One `freq_probes.jsonl` line: a key and the reference's `tokenize` output.
#[derive(Deserialize)]
pub(super) struct FreqProbe {
    pub(super) key: String,
    pub(super) tokens: Vec<String>,
}

/// Gate B's expansion goldens (design §1.2).
#[derive(Deserialize)]
pub(super) struct ExpansionSpec {
    /// Total `(query, hop)` records in `expansion.jsonl`.
    pub(super) cases: usize,
    pub(super) fixtures: Vec<ExpansionFixture>,
}

/// One expansion fixture: the Python index its records replay against.
#[derive(Deserialize)]
pub(super) struct ExpansionFixture {
    pub(super) fixture: String,
    pub(super) index: String,
    #[serde(default)]
    pub(super) index_sha256: Option<String>,
    pub(super) chunks: usize,
    pub(super) signature: String,
    pub(super) records: usize,
}

/// One `expansion.jsonl` line.  `stage` decides which fields are meaningful:
/// `expansion` replays `search_sag2`'s hop, `retrieve` calls
/// `retrieve_expansion` directly, `repair` calls `repair_names`.
#[derive(Deserialize)]
pub(super) struct ExpansionLine {
    pub(super) case_id: String,
    pub(super) stage: String,
    pub(super) fixture: String,
    #[serde(default)]
    pub(super) query: Option<String>,
    #[serde(default)]
    pub(super) seeds: Vec<SeedGolden>,
    #[serde(default)]
    pub(super) terms: Vec<String>,
    #[serde(default)]
    pub(super) term_scores: Vec<TermScoreGolden>,
    #[serde(default)]
    pub(super) expression: Option<String>,
    #[serde(default)]
    pub(super) excluded: Vec<i64>,
    #[serde(default)]
    pub(super) limit: Option<usize>,
    #[serde(default)]
    pub(super) term_limit: Option<usize>,
    #[serde(default)]
    pub(super) input_terms: Vec<InputTermGolden>,
    #[serde(default)]
    pub(super) queries: Vec<QueryGolden>,
    #[serde(default)]
    pub(super) hits: Vec<ExpansionHitGolden>,
    #[serde(default)]
    pub(super) text: Option<String>,
    #[serde(default)]
    pub(super) repaired: Option<String>,
}

/// A seed's replayed fields (`seed["document_id"]`, `["jev_score"]`,
/// `["content"]`).  `jev_score` is a JSON number, and the exporter writes
/// Python's shortest round-tripping `repr`, so it parses back bit-identically.
#[derive(Deserialize)]
pub(super) struct SeedGolden {
    pub(super) document_id: i64,
    pub(super) jev_score: f64,
    pub(super) content: String,
}

/// One `term_scores[]` record, every `f64` as raw `struct.pack('<d')` bits.
#[derive(Deserialize)]
pub(super) struct TermScoreGolden {
    pub(super) term: String,
    pub(super) score_bits: String,
    pub(super) unweighted_score_bits: String,
    pub(super) seed_weight_bits: String,
    pub(super) seed_jev_score_bits: String,
    pub(super) term_frequency: i64,
    pub(super) document_frequency: i64,
    pub(super) query_context_score_bits: String,
    pub(super) seed_document_id: i64,
    pub(super) kind: String,
    #[serde(default)]
    pub(super) name: Option<String>,
}

/// A `retrieve` record's input term (`term`, `kind`, optional `name`).
#[derive(Deserialize)]
pub(super) struct InputTermGolden {
    pub(super) term: String,
    pub(super) kind: String,
    #[serde(default)]
    pub(super) name: Option<String>,
}

/// One `queries[]` record (`sag2.py:723-733`).
#[derive(Deserialize)]
pub(super) struct QueryGolden {
    pub(super) term: String,
    pub(super) term_rank: usize,
    pub(super) kind: String,
    pub(super) match_expression: String,
    pub(super) ranking_expression: String,
    pub(super) retrieved_count: usize,
    pub(super) selected: Vec<SelectedGolden>,
}

/// One `selected[]` entry.
#[derive(Deserialize)]
pub(super) struct SelectedGolden {
    pub(super) document_id: i64,
    pub(super) bm25_rank: usize,
    pub(super) bm25_score_bits: String,
}

/// One `hits[]` record: the interleaved order is the comparison.
#[derive(Deserialize)]
pub(super) struct ExpansionHitGolden {
    pub(super) id: i64,
    pub(super) document_id: i64,
    pub(super) score_bits: String,
    pub(super) expansion_term: String,
    pub(super) expansion_term_rank: usize,
    pub(super) expansion_bm25_rank: usize,
}

/// Gate D's Rust-vs-Python index baseline count (`index_expected.jsonl`).
#[derive(Deserialize)]
pub(super) struct IndexExpectedSpec {
    pub(super) fixtures: usize,
    /// Design §1.4 D4 probe count (24).
    pub(super) probes: usize,
}

/// Gate D's segment count (`tokenizer.jsonl`).
#[derive(Deserialize)]
pub(super) struct TokenizerSpec {
    pub(super) segments: usize,
}

/// Gate D's ASCII cross-product count (`ascii_runs.jsonl`).
#[derive(Deserialize)]
pub(super) struct AsciiRunsSpec {
    pub(super) runs: usize,
}

/// One exhaustive Unicode table: fixed-width records, one per code point.
#[derive(Deserialize)]
pub(super) struct UnicodeTableSpec {
    pub(super) path: String,
    pub(super) magic: String,
    pub(super) record_bytes: usize,
    pub(super) codepoints: usize,
}

/// One sparse Unicode table: only the code points whose result is not identity.
#[derive(Deserialize)]
pub(super) struct UnicodeSparseSpec {
    pub(super) path: String,
    pub(super) magic: String,
    pub(super) records: usize,
}

/// Identity of the reference source set the goldens were exported from (§7.1).
#[derive(Deserialize)]
pub(super) struct ManifestReference {
    pub(super) sag2_py_sha256: String,
    pub(super) sag2_rank_py_sha256: String,
    pub(super) chunking_py_sha256: String,
    pub(super) commit: String,
}

#[derive(Deserialize)]
pub(super) struct ManifestFile {
    pub(super) path: String,
    pub(super) sha256: String,
    #[serde(default)]
    pub(super) lines: Option<usize>,
    #[serde(default)]
    pub(super) records: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct ManifestFixture {
    pub(super) fixture: String,
    pub(super) index: String,
    /// `null` for a `source_dir` fixture: its bytes embed the absolute build
    /// tree, so no reference index is shipped.
    #[serde(default)]
    pub(super) index_sha256: Option<String>,
    pub(super) chunks: usize,
    pub(super) signature: String,
}

#[derive(Deserialize)]
pub(super) struct Case {
    pub(super) case_id: String,
    pub(super) fixture: String,
    pub(super) expression: String,
    pub(super) excluded: Vec<i64>,
    pub(super) limit: usize,
    pub(super) term: Option<String>,
    pub(super) ids: Vec<i64>,
    pub(super) document_ids: Vec<i64>,
    pub(super) scores_bits: Vec<String>,
    /// The §1.1 materialisation fields, in ranked order.
    pub(super) hits: Vec<HitGolden>,
    #[serde(default)]
    pub(super) error: Option<String>,
}

/// One expected hit: every field design §1.1 compares, in serialised form.
#[derive(Deserialize)]
pub(super) struct HitGolden {
    pub(super) id: i64,
    pub(super) document_id: i64,
    pub(super) title: String,
    pub(super) heading: String,
    pub(super) content: String,
    pub(super) spans: String,
    pub(super) characters: i64,
    pub(super) source_id: String,
    pub(super) score_bits: String,
}
