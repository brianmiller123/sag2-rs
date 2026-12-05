//! Gate B: pyuca's sort keys and the expansion records (design §4.4, §5.5).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::process::ExitCode;

use sag2_index::{
    open_readonly, CorpusIndex, ExpansionQuery, ExpansionTerm, Profile, QueryOptions, Seed,
};
use serde::Deserialize;

use super::manifest::{
    ExpansionHitGolden, ExpansionLine, Manifest, QueryGolden, SortkeysSpec, TermScoreGolden,
};
use super::preflight::{preflight, verify_manifest_files, SQLITE_ALLOWLIST};
use super::report::{push_gate_failure, write_report, Failure, MAX_FAILURES};
use super::values::{bits_to_f64, display_text, gunzip, sha256_hex, within_tolerance};
use super::Options;

/// Gate B `sortkeys`: pyuca 1.2's `sort_key` over the vocabulary, every code
/// point and 200,000 comparison pairs (design §5.5).
///
/// This is the one gate that must fail even when no existing fixture changes:
/// the term set is open, so a code point that appears tomorrow may collate
/// differently.  Keys are compared element-wise (`eq_json` on integer arrays),
/// then the sorted order is compared as a sequence, then the comparison signs
/// are checked independently.
pub(super) fn run_gate_b(options: &Options) -> Result<ExitCode, String> {
    let fixtures = options
        .fixtures
        .clone()
        .unwrap_or_else(|| vec!["sortkeys".to_owned()]);
    for fixture in &fixtures {
        if fixture != "sortkeys" && fixture != "expansion" {
            return Err(format!(
                "gate B fixture {fixture} is not implemented; sortkeys and expansion have goldens"
            ));
        }
    }
    let manifest = preflight(options)?;

    let mut failures: Vec<Failure> = Vec::new();
    let mut ulp_flips: Vec<serde_json::Value> = Vec::new();
    let mut sections = serde_json::Map::new();
    let mut passed = true;
    for fixture in &fixtures {
        let section = match fixture.as_str() {
            "sortkeys" => {
                verify_manifest_files(
                    options,
                    &manifest,
                    &[
                        "sk_vocab.jsonl",
                        "sk_cp.bin.gz",
                        "sk_pairs.bin.gz",
                        // The port's NFD must exist for `sort_key` to be
                        // pyuca's; the digest check makes the table part of
                        // this gate's inputs.
                        "unicode_nfd.bin.gz",
                    ],
                )?;
                let spec = manifest
                    .sortkeys
                    .as_ref()
                    .ok_or_else(|| "manifest has no sortkeys section".to_owned())?;
                gate_b_sortkeys(options, spec, &mut failures)?
            }
            "expansion" => gate_b_expansion(options, &manifest, &mut failures, &mut ulp_flips)?,
            _ => unreachable!("fixture names were validated above"),
        };
        passed &= section["passed"].as_bool().unwrap_or(false);
        sections.insert(fixture.clone(), section);
    }
    passed &= failures.is_empty() && ulp_flips.is_empty();

    println!(
        "gate B ({}): {} failures",
        fixtures.join(","),
        failures.len()
    );
    for failure in failures.iter().take(10) {
        println!(
            "  {} {}: expected {}, got {}",
            failure.case_id, failure.path, failure.expected, failure.actual
        );
    }

    let report = serde_json::json!({
        "golden": {
            "dir": options.golden.display().to_string(),
            "generated_by": format!("export_golden.py@{}", manifest.generator_version),
            "python": manifest.python,
            "sqlite": manifest.sqlite,
            "runtime_sqlite": sag2_index::sqlite_version(),
            "reference": {
                "dir": options.reference.display().to_string(),
                "commit": manifest.reference.commit,
            },
        },
        "toolchain": {
            "sqlite_allowlist": SQLITE_ALLOWLIST,
            "jieba": manifest.jieba,
            "pyuca": manifest.pyuca,
            "unicode": manifest.unicode,
        },
        "tolerances": {"level": "S", "f64": "bits", "ids": "exact"},
        "gates": {"B": {
            "fixtures": fixtures,
            "sections": sections,
        }},
        "excluded_fields": [],
        "excluded_checks": ["db_physical_bytes"],
        "failures": failures,
        "ulp_flips": ulp_flips,
        "unsupported": [],
    });
    write_report(&options.report, &report);
    Ok(if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

/// One `sk_vocab.jsonl` line.
#[derive(Deserialize)]
struct SortkeyLine {
    term: String,
    key: Vec<u32>,
    /// Position in Python's stable `sorted(terms, key=collator.sort_key)`.
    rank: usize,
}

fn gate_b_sortkeys(
    options: &Options,
    spec: &SortkeysSpec,
    failures: &mut Vec<Failure>,
) -> Result<serde_json::Value, String> {
    let failures_before = failures.len();

    // sk_vocab: element-wise keys, then the sorted sequence.
    let vocab_path = options.golden.join("sk_vocab.jsonl");
    let vocab_text = fs::read_to_string(&vocab_path)
        .map_err(|error| format!("cannot read {}: {error}", vocab_path.display()))?;
    let mut lines: Vec<SortkeyLine> = Vec::new();
    for (number, line) in vocab_text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let parsed: SortkeyLine = serde_json::from_str(line)
            .map_err(|error| format!("{}:{}: {error}", vocab_path.display(), number + 1))?;
        if parsed.rank >= spec.vocab.terms {
            return Err(format!(
                "{}:{}: rank {} is outside the manifest's {} terms",
                vocab_path.display(),
                number + 1,
                parsed.rank,
                spec.vocab.terms
            ));
        }
        lines.push(parsed);
    }
    if lines.len() != spec.vocab.terms {
        return Err(format!(
            "golden inconsistency: sk_vocab.jsonl holds {} terms, manifest says {}",
            lines.len(),
            spec.vocab.terms
        ));
    }
    let mut vocab_key_diffs = 0_usize;
    let mut rust_keys: Vec<Vec<u32>> = Vec::with_capacity(lines.len());
    for line in &lines {
        let actual = sag2_core::sort_key(&line.term);
        rust_keys.push(actual.clone());
        if actual != line.key {
            vocab_key_diffs += 1;
            if failures.len() < MAX_FAILURES {
                failures.push(Failure {
                    case_id: format!("sortkey/vocab/{}", line.term),
                    path: "key".to_owned(),
                    expected: format!("{:?}", line.key),
                    actual: format!("{actual:?}"),
                    delta: None,
                });
            }
        }
    }
    // Rust's `Vec<u32>` ordering is Python's tuple ordering: lexicographic,
    // and a shorter prefix sorts first.
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by(|left, right| rust_keys[*left].cmp(&rust_keys[*right]));
    let mut expected_by_rank: Vec<&str> = vec![""; lines.len()];
    for line in &lines {
        expected_by_rank[line.rank] = line.term.as_str();
    }
    let mut vocab_order_diffs = 0_usize;
    for (position, index) in order.iter().enumerate() {
        if lines[*index].rank != position {
            vocab_order_diffs += 1;
            if failures.len() < MAX_FAILURES {
                failures.push(Failure {
                    case_id: "sortkey/vocab/order".to_owned(),
                    path: format!("position {position}"),
                    expected: expected_by_rank[position].to_owned(),
                    actual: lines[*index].term.clone(),
                    delta: None,
                });
            }
        }
    }

    // sk_cp: every code point.  Lone surrogates are not scalar values, so the
    // golden records them but `sort_key` cannot be handed one (the same
    // boundary Gate D draws for its exhaustive tables).
    let cp_path = options.golden.join("sk_cp.bin.gz");
    let compressed = fs::read(&cp_path)
        .map_err(|error| format!("cannot read {}: {error}", cp_path.display()))?;
    let data = gunzip(&cp_path, &compressed)?;
    if data.len() < 12 || &data[..8] != spec.codepoints.magic.as_bytes() {
        return Err(format!(
            "{} does not start with the manifest magic",
            cp_path.display()
        ));
    }
    let count =
        u32::from_le_bytes(data[8..12].try_into().expect("sortkey codepoint count")) as usize;
    if count != spec.codepoints.codepoints {
        return Err(format!(
            "golden inconsistency: {} holds {count} code points, manifest says {}",
            cp_path.display(),
            spec.codepoints.codepoints
        ));
    }
    let mut codepoints_checked = 0_usize;
    let mut surrogates_skipped = 0_usize;
    let mut codepoint_diffs = 0_usize;
    let mut offset = 12_usize;
    for cp in 0..count {
        if offset >= data.len() {
            return Err(format!("{} ends before code point {cp}", cp_path.display()));
        }
        let length = data[offset] as usize;
        offset += 1;
        if length > spec.codepoints.max_weights || offset + 2 * length > data.len() {
            return Err(format!(
                "{}: U+{cp:04X} declares {length} weights, manifest allows {}",
                cp_path.display(),
                spec.codepoints.max_weights
            ));
        }
        let expected: Vec<u32> = (0..length)
            .map(|index| {
                let at = offset + 2 * index;
                u32::from(u16::from_le_bytes(
                    data[at..at + 2].try_into().expect("sortkey weight"),
                ))
            })
            .collect();
        offset += 2 * length;
        if (0xD800..=0xDFFF).contains(&cp) {
            surrogates_skipped += 1;
            continue;
        }
        codepoints_checked += 1;
        let character = char::from_u32(cp as u32).expect("scalar value");
        let actual = sag2_core::sort_key(&character.to_string());
        if actual != expected {
            codepoint_diffs += 1;
            if failures.len() < MAX_FAILURES {
                failures.push(Failure {
                    case_id: "sortkey/codepoints".to_owned(),
                    path: format!("U+{cp:04X}"),
                    expected: format!("{expected:?}"),
                    actual: format!("{actual:?}"),
                    delta: None,
                });
            }
        }
    }
    if offset != data.len() {
        return Err(format!(
            "{} holds {} trailing bytes after {count} records",
            cp_path.display(),
            data.len() - offset
        ));
    }

    // sk_pairs: the sign of the comparison, independent of the key arrays.
    let pairs_path = options.golden.join("sk_pairs.bin.gz");
    let compressed = fs::read(&pairs_path)
        .map_err(|error| format!("cannot read {}: {error}", pairs_path.display()))?;
    let data = gunzip(&pairs_path, &compressed)?;
    if data.len() < 12 || &data[..8] != spec.pairs.magic.as_bytes() {
        return Err(format!(
            "{} does not start with the manifest magic",
            pairs_path.display()
        ));
    }
    let count = u32::from_le_bytes(data[8..12].try_into().expect("sortkey pair count")) as usize;
    if count != spec.pairs.pairs {
        return Err(format!(
            "golden inconsistency: {} holds {count} pairs, manifest says {}",
            pairs_path.display(),
            spec.pairs.pairs
        ));
    }
    if data.len() != 12 + count * 10 {
        return Err(format!(
            "{} holds {} bytes, {count} 10-byte records need {}",
            pairs_path.display(),
            data.len(),
            12 + count * 10
        ));
    }
    let mut pairs_checked = 0_usize;
    let mut pair_diffs = 0_usize;
    for index in 0..count {
        let base = 12 + index * 10;
        let kind = data[base];
        let left = u32::from_le_bytes(data[base + 1..base + 5].try_into().expect("pair a"));
        let right = u32::from_le_bytes(data[base + 5..base + 9].try_into().expect("pair b"));
        let expected = data[base + 9] as i8;
        let (left_term, right_term) = match kind {
            0 => (
                char::from_u32(left)
                    .ok_or_else(|| format!("sortkey pair {index}: U+{left:04X} is not scalar"))?
                    .to_string(),
                char::from_u32(right)
                    .ok_or_else(|| format!("sortkey pair {index}: U+{right:04X} is not scalar"))?
                    .to_string(),
            ),
            1 => (
                lines
                    .get(left as usize)
                    .ok_or_else(|| {
                        format!("sortkey pair {index}: index {left} is outside sk_vocab")
                    })?
                    .term
                    .clone(),
                lines
                    .get(right as usize)
                    .ok_or_else(|| {
                        format!("sortkey pair {index}: index {right} is outside sk_vocab")
                    })?
                    .term
                    .clone(),
            ),
            other => {
                return Err(format!(
                    "{}: pair {index} has unknown kind {other}",
                    pairs_path.display()
                ))
            }
        };
        pairs_checked += 1;
        let actual = match sag2_core::sort_key(&left_term).cmp(&sag2_core::sort_key(&right_term)) {
            std::cmp::Ordering::Less => -1_i8,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
        if actual != expected {
            pair_diffs += 1;
            if failures.len() < MAX_FAILURES {
                failures.push(Failure {
                    case_id: "sortkey/pairs".to_owned(),
                    path: format!("pair {index}"),
                    expected: format!("{expected} ({left_term:?} vs {right_term:?})"),
                    actual: actual.to_string(),
                    delta: None,
                });
            }
        }
    }

    println!(
        "sortkeys: {} terms ({} key diffs, {} order diffs), \
         {codepoints_checked} code points ({codepoint_diffs} diffs, {surrogates_skipped} surrogates), \
         {pairs_checked} pairs ({pair_diffs} diffs)",
        lines.len(),
        vocab_key_diffs,
        vocab_order_diffs
    );
    let passed = failures_before == failures.len()
        && vocab_key_diffs == 0
        && vocab_order_diffs == 0
        && codepoint_diffs == 0
        && pair_diffs == 0;
    Ok(serde_json::json!({
        "vocab_terms": lines.len(),
        "vocab_key_diffs": vocab_key_diffs,
        "vocab_order_diffs": vocab_order_diffs,
        "codepoints_checked": codepoints_checked,
        "surrogates_skipped": surrogates_skipped,
        "codepoint_diffs": codepoint_diffs,
        "pairs_checked": pairs_checked,
        "pair_diffs": pair_diffs,
        "passed": passed,
    }))
}

/// Gate B `expansion`: replay `expansion_terms` + `retrieve_expansion` from
/// the recorded `(query, hop)` inputs (design §1.2).
///
/// Every ordered field is compared: `terms`, `term_scores` (with `f64`s
/// compared by bits), `queries[].ranking_expression` byte for byte,
/// `queries[].term_rank`/`retrieved_count`/`selected[]`, and the interleaved
/// `hits` sequence.  `repair` records add `repair_names` and `retrieve`
/// records add direct `retrieve_expansion` calls, which is how design §6.2's
/// alias matrix and the `title_phrases` grounding branch stay covered.
fn gate_b_expansion(
    options: &Options,
    manifest: &Manifest,
    failures: &mut Vec<Failure>,
    ulp_flips: &mut Vec<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    verify_manifest_files(options, manifest, &["expansion.jsonl"])?;
    let spec = manifest
        .expansion
        .as_ref()
        .ok_or_else(|| "manifest has no expansion section".to_owned())?;
    let path = options.golden.join("expansion.jsonl");
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut lines: Vec<ExpansionLine> = Vec::new();
    for (number, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        lines.push(
            serde_json::from_str(line)
                .map_err(|error| format!("{}:{}: {error}", path.display(), number + 1))?,
        );
    }
    if lines.len() != spec.cases {
        return Err(format!(
            "golden inconsistency: expansion.jsonl holds {} records, manifest says {}",
            lines.len(),
            spec.cases
        ));
    }

    // Design §7.3: the reference indexes are the default; `--index-dir`
    // replays against indexes this crate built, and a missing fixture there is
    // a tooling failure rather than a silent fallback.
    let index_directory = options
        .index_dir
        .clone()
        .unwrap_or_else(|| options.golden.join("indexes"));
    let mut indexes: BTreeMap<String, CorpusIndex> = BTreeMap::new();
    let mut provenance: Vec<serde_json::Value> = Vec::new();
    for fixture in &spec.fixtures {
        let counted = lines
            .iter()
            .filter(|line| line.fixture == fixture.fixture)
            .count();
        if counted != fixture.records {
            return Err(format!(
                "golden inconsistency: {} has {counted} records, manifest says {}",
                fixture.fixture, fixture.records
            ));
        }
        let source = index_directory.join(&fixture.index);
        let bytes = fs::read(&source).map_err(|error| {
            if options.index_dir.is_some() {
                format!(
                    "fixture {} has no index at {} (--index-dir): {error}",
                    fixture.fixture,
                    source.display()
                )
            } else {
                format!("cannot read {}: {error}", source.display())
            }
        })?;
        let digest = sha256_hex(&bytes);
        let manifest_verified = fixture.index_sha256.as_deref() == Some(digest.as_str());
        if options.index_dir.is_none() && !manifest_verified {
            return Err(format!(
                "{} does not match the manifest sha256",
                fixture.index
            ));
        }
        fs::create_dir_all(&options.cache)
            .map_err(|error| format!("cannot create {}: {error}", options.cache.display()))?;
        let cached = options.cache.join(&fixture.index);
        fs::write(&cached, &bytes)
            .map_err(|error| format!("cannot write {}: {error}", cached.display()))?;
        let index = open_readonly(
            &cached,
            &fixture.signature,
            Profile::Sag2ZhV1,
            QueryOptions::default(),
        )
        .map_err(|error| format!("cannot open expansion fixture {}: {error}", fixture.fixture))?;
        if index.statistics().total as usize != fixture.chunks {
            return Err(format!(
                "fixture {} holds {} chunks, manifest says {}",
                fixture.fixture,
                index.statistics().total,
                fixture.chunks
            ));
        }
        provenance.push(serde_json::json!({
            "fixture": fixture.fixture,
            "path": source.display().to_string(),
            "sha256": digest,
            "manifest_sha256": fixture.index_sha256,
            "manifest_verified": manifest_verified,
        }));
        indexes.insert(fixture.fixture.clone(), index);
    }

    let mut per_fixture: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut stages: BTreeMap<String, usize> = BTreeMap::new();
    for line in &lines {
        let index = indexes
            .get(&line.fixture)
            .ok_or_else(|| format!("fixture {} was not opened", line.fixture))?;
        let before = failures.len();
        match line.stage.as_str() {
            "expansion" => check_expansion_record(index, line, failures, ulp_flips)?,
            "retrieve" => check_retrieve_record(index, line, failures, ulp_flips)?,
            "repair" => check_repair_record(index, line, failures)?,
            other => {
                return Err(format!("{}: unknown stage {other}", line.case_id));
            }
        }
        let entry = per_fixture.entry(line.fixture.clone()).or_insert((0, 0));
        entry.0 += 1;
        if failures.len() == before {
            entry.1 += 1;
        }
        *stages.entry(line.stage.clone()).or_insert(0) += 1;
    }

    let passed_cases = per_fixture
        .values()
        .map(|(_, passed)| passed)
        .sum::<usize>();
    println!(
        "{:<12} {:>7} {:>7} {:>7}",
        "fixture", "cases", "passed", "failed"
    );
    for (fixture, (total, passed)) in &per_fixture {
        println!(
            "{:<12} {:>7} {:>7} {:>7}",
            fixture,
            total,
            passed,
            total - passed
        );
    }
    println!(
        "gate B expansion: {} records ({}), {} passed, {} failed",
        lines.len(),
        stages
            .iter()
            .map(|(stage, count)| format!("{stage} {count}"))
            .collect::<Vec<_>>()
            .join(", "),
        passed_cases,
        lines.len() - passed_cases
    );

    Ok(serde_json::json!({
        "cases": lines.len(),
        "passed_cases": passed_cases,
        "failed": lines.len() - passed_cases,
        "stages": stages,
        "indexes": {
            "dir": index_directory.display().to_string(),
            "source": if options.index_dir.is_some() { "index_dir" } else { "golden" },
            "fixtures": provenance,
        },
        "fixtures": per_fixture.iter().map(|(fixture, (total, passed))| {
            serde_json::json!({"fixture": fixture, "cases": total, "passed": passed})
        }).collect::<Vec<_>>(),
        "passed": failures.is_empty() && ulp_flips.is_empty(),
    }))
}

/// Replay one `expansion` record: the seed sentences in, the §1.2 fields out.
fn check_expansion_record(
    index: &CorpusIndex,
    line: &ExpansionLine,
    failures: &mut Vec<Failure>,
    ulp_flips: &mut Vec<serde_json::Value>,
) -> Result<(), String> {
    let query = line
        .query
        .as_deref()
        .ok_or_else(|| format!("{}: expansion record without query", line.case_id))?;
    let term_limit = line
        .term_limit
        .ok_or_else(|| format!("{}: expansion record without term_limit", line.case_id))?;
    let expression = line
        .expression
        .as_deref()
        .ok_or_else(|| format!("{}: expansion record without expression", line.case_id))?;
    let limit = line
        .limit
        .ok_or_else(|| format!("{}: expansion record without limit", line.case_id))?;
    let seeds: Vec<Seed> = line
        .seeds
        .iter()
        .map(|seed| Seed {
            document_id: seed.document_id,
            jev_score: seed.jev_score,
            content: seed.content.clone(),
        })
        .collect();
    let terms = index
        .expansion_terms(query, &seeds, term_limit)
        .map_err(|error| format!("{}: expansion_terms: {error}", line.case_id))?;
    compare_terms(failures, &line.case_id, "terms", &line.terms, &terms);
    compare_term_scores(
        failures,
        ulp_flips,
        &line.case_id,
        &line.term_scores,
        &terms,
    );
    let excluded: BTreeSet<i64> = line.excluded.iter().copied().collect();
    let (hits, queries) = index
        .retrieve_expansion(expression, &terms, &excluded, limit)
        .map_err(|error| format!("{}: retrieve_expansion: {error}", line.case_id))?;
    compare_queries(failures, ulp_flips, &line.case_id, &line.queries, &queries);
    compare_expansion_hits(failures, ulp_flips, &line.case_id, &line.hits, &hits);
    Ok(())
}

/// Replay one `retrieve` record: explicit input terms, the same comparisons.
fn check_retrieve_record(
    index: &CorpusIndex,
    line: &ExpansionLine,
    failures: &mut Vec<Failure>,
    ulp_flips: &mut Vec<serde_json::Value>,
) -> Result<(), String> {
    let expression = line
        .expression
        .as_deref()
        .ok_or_else(|| format!("{}: retrieve record without expression", line.case_id))?;
    let limit = line
        .limit
        .ok_or_else(|| format!("{}: retrieve record without limit", line.case_id))?;
    let mut terms: Vec<ExpansionTerm> = Vec::with_capacity(line.input_terms.len());
    for input in &line.input_terms {
        terms.push(ExpansionTerm {
            term: input.term.clone(),
            score: 0.0,
            unweighted_score: 0.0,
            seed_weight: 0.0,
            seed_jev_score: 0.0,
            idf: 0.0,
            term_frequency: 0,
            document_frequency: 0,
            query_context_score: 0.0,
            seed_document_id: 0,
            kind: expansion_kind(&line.case_id, &input.kind)?,
            name: input.name.clone(),
        });
    }
    let excluded: BTreeSet<i64> = line.excluded.iter().copied().collect();
    let (hits, queries) = index
        .retrieve_expansion(expression, &terms, &excluded, limit)
        .map_err(|error| format!("{}: retrieve_expansion: {error}", line.case_id))?;
    compare_queries(failures, ulp_flips, &line.case_id, &line.queries, &queries);
    compare_expansion_hits(failures, ulp_flips, &line.case_id, &line.hits, &hits);
    Ok(())
}

/// Replay one `repair` record: `repair_names(text, excluded)`.
fn check_repair_record(
    index: &CorpusIndex,
    line: &ExpansionLine,
    failures: &mut Vec<Failure>,
) -> Result<(), String> {
    let text = line
        .text
        .as_deref()
        .ok_or_else(|| format!("{}: repair record without text", line.case_id))?;
    let expected = line
        .repaired
        .as_deref()
        .ok_or_else(|| format!("{}: repair record without repaired", line.case_id))?;
    let excluded: BTreeSet<i64> = line.excluded.iter().copied().collect();
    let actual = index
        .repair_names(text, &excluded)
        .map_err(|error| format!("{}: repair_names: {error}", line.case_id))?;
    if actual != expected {
        push_gate_failure(
            failures,
            &line.case_id,
            "repaired",
            display_text(expected),
            display_text(&actual),
        );
    }
    Ok(())
}

fn expansion_kind(case_id: &str, kind: &str) -> Result<sag2_index::ExpansionKind, String> {
    match kind {
        "name_phrase" => Ok(sag2_index::ExpansionKind::NamePhrase),
        "word" => Ok(sag2_index::ExpansionKind::Word),
        other => Err(format!("{case_id}: unknown expansion kind {other}")),
    }
}

/// `terms`: the ordered term strings, byte for byte (§1.2).
fn compare_terms(
    failures: &mut Vec<Failure>,
    case_id: &str,
    prefix: &str,
    expected: &[String],
    actual: &[ExpansionTerm],
) {
    if expected.len() != actual.len() {
        push_gate_failure(
            failures,
            case_id,
            format!("{prefix}.len"),
            expected.len().to_string(),
            actual.len().to_string(),
        );
    }
    for (position, expected) in expected.iter().enumerate() {
        let Some(actual) = actual.get(position) else {
            break;
        };
        if *expected != actual.term {
            push_gate_failure(
                failures,
                case_id,
                format!("{prefix}[{position}]"),
                display_text(expected),
                display_text(&actual.term),
            );
        }
    }
}

/// `term_scores`: every ordered field, `f64` by bits (§1.0 layer S).
fn compare_term_scores(
    failures: &mut Vec<Failure>,
    ulp_flips: &mut Vec<serde_json::Value>,
    case_id: &str,
    expected: &[TermScoreGolden],
    actual: &[ExpansionTerm],
) {
    if expected.len() != actual.len() {
        push_gate_failure(
            failures,
            case_id,
            "term_scores.len",
            expected.len().to_string(),
            actual.len().to_string(),
        );
    }
    for (position, expected) in expected.iter().enumerate() {
        let Some(actual) = actual.get(position) else {
            break;
        };
        let field = |name: &str| format!("term_scores[{position}].{name}");
        if expected.term != actual.term {
            push_gate_failure(
                failures,
                case_id,
                field("term"),
                display_text(&expected.term),
                display_text(&actual.term),
            );
        }
        let kind = expansion_kind(case_id, &expected.kind);
        match kind {
            Ok(kind) if kind == actual.kind => {}
            Ok(_) => push_gate_failure(
                failures,
                case_id,
                field("kind"),
                expected.kind.clone(),
                actual.kind.as_str().to_owned(),
            ),
            Err(message) => push_gate_failure(
                failures,
                case_id,
                field("kind"),
                expected.kind.clone(),
                message,
            ),
        }
        if expected.name != actual.name {
            push_gate_failure(
                failures,
                case_id,
                field("name"),
                format!("{:?}", expected.name),
                format!("{:?}", actual.name),
            );
        }
        if expected.term_frequency != actual.term_frequency {
            push_gate_failure(
                failures,
                case_id,
                field("term_frequency"),
                expected.term_frequency.to_string(),
                actual.term_frequency.to_string(),
            );
        }
        if expected.document_frequency != actual.document_frequency {
            push_gate_failure(
                failures,
                case_id,
                field("document_frequency"),
                expected.document_frequency.to_string(),
                actual.document_frequency.to_string(),
            );
        }
        if expected.seed_document_id != actual.seed_document_id {
            push_gate_failure(
                failures,
                case_id,
                field("seed_document_id"),
                expected.seed_document_id.to_string(),
                actual.seed_document_id.to_string(),
            );
        }
        for (name, expected_bits, actual_value) in [
            ("score", &expected.score_bits, actual.score),
            (
                "unweighted_score",
                &expected.unweighted_score_bits,
                actual.unweighted_score,
            ),
            (
                "seed_weight",
                &expected.seed_weight_bits,
                actual.seed_weight,
            ),
            (
                "seed_jev_score",
                &expected.seed_jev_score_bits,
                actual.seed_jev_score,
            ),
            (
                "query_context_score",
                &expected.query_context_score_bits,
                actual.query_context_score,
            ),
        ] {
            compare_bits(
                failures,
                ulp_flips,
                case_id,
                field(name),
                expected_bits,
                actual_value,
            );
        }
    }
}

/// `queries[]`: `ranking_expression` byte for byte, then rank/count/selected.
fn compare_queries(
    failures: &mut Vec<Failure>,
    ulp_flips: &mut Vec<serde_json::Value>,
    case_id: &str,
    expected: &[QueryGolden],
    actual: &[ExpansionQuery],
) {
    if expected.len() != actual.len() {
        push_gate_failure(
            failures,
            case_id,
            "queries.len",
            expected.len().to_string(),
            actual.len().to_string(),
        );
    }
    for (position, expected) in expected.iter().enumerate() {
        let Some(actual) = actual.get(position) else {
            break;
        };
        let field = |name: &str| format!("queries[{position}].{name}");
        for (name, expected, actual) in [
            ("term", &expected.term, &actual.term),
            ("kind", &expected.kind, &actual.kind.as_str().to_owned()),
            (
                "match_expression",
                &expected.match_expression,
                &actual.match_expression,
            ),
            (
                "ranking_expression",
                &expected.ranking_expression,
                &actual.ranking_expression,
            ),
        ] {
            if expected != actual {
                push_gate_failure(
                    failures,
                    case_id,
                    field(name),
                    display_text(expected),
                    display_text(actual),
                );
            }
        }
        if expected.term_rank != actual.term_rank {
            push_gate_failure(
                failures,
                case_id,
                field("term_rank"),
                expected.term_rank.to_string(),
                actual.term_rank.to_string(),
            );
        }
        if expected.retrieved_count != actual.retrieved_count {
            push_gate_failure(
                failures,
                case_id,
                field("retrieved_count"),
                expected.retrieved_count.to_string(),
                actual.retrieved_count.to_string(),
            );
        }
        if expected.selected.len() != actual.selected.len() {
            push_gate_failure(
                failures,
                case_id,
                field("selected.len"),
                expected.selected.len().to_string(),
                actual.selected.len().to_string(),
            );
        }
        for (index, expected) in expected.selected.iter().enumerate() {
            let Some(actual) = actual.selected.get(index) else {
                break;
            };
            if expected.document_id != actual.document_id {
                push_gate_failure(
                    failures,
                    case_id,
                    field(&format!("selected[{index}].document_id")),
                    expected.document_id.to_string(),
                    actual.document_id.to_string(),
                );
            }
            if expected.bm25_rank != actual.bm25_rank {
                push_gate_failure(
                    failures,
                    case_id,
                    field(&format!("selected[{index}].bm25_rank")),
                    expected.bm25_rank.to_string(),
                    actual.bm25_rank.to_string(),
                );
            }
            compare_bits(
                failures,
                ulp_flips,
                case_id,
                field(&format!("selected[{index}].bm25_score")),
                &expected.bm25_score_bits,
                actual.bm25_score,
            );
        }
    }
}

/// `hits`: the interleaved sequence, every field in order (§1.2).
fn compare_expansion_hits(
    failures: &mut Vec<Failure>,
    ulp_flips: &mut Vec<serde_json::Value>,
    case_id: &str,
    expected: &[ExpansionHitGolden],
    actual: &[sag2_index::ExpansionHit],
) {
    if expected.len() != actual.len() {
        push_gate_failure(
            failures,
            case_id,
            "hits.len",
            expected.len().to_string(),
            actual.len().to_string(),
        );
    }
    for (position, expected) in expected.iter().enumerate() {
        let Some(actual) = actual.get(position) else {
            break;
        };
        let field = |name: &str| format!("hits[{position}].{name}");
        for (name, expected, actual) in [
            ("id", expected.id, actual.id),
            ("document_id", expected.document_id, actual.document_id),
        ] {
            if expected != actual {
                push_gate_failure(
                    failures,
                    case_id,
                    field(name),
                    expected.to_string(),
                    actual.to_string(),
                );
            }
        }
        if expected.expansion_term != actual.expansion_term {
            push_gate_failure(
                failures,
                case_id,
                field("expansion_term"),
                display_text(&expected.expansion_term),
                display_text(&actual.expansion_term),
            );
        }
        if expected.expansion_term_rank != actual.expansion_term_rank {
            push_gate_failure(
                failures,
                case_id,
                field("expansion_term_rank"),
                expected.expansion_term_rank.to_string(),
                actual.expansion_term_rank.to_string(),
            );
        }
        if expected.expansion_bm25_rank != actual.expansion_bm25_rank {
            push_gate_failure(
                failures,
                case_id,
                field("expansion_bm25_rank"),
                expected.expansion_bm25_rank.to_string(),
                actual.expansion_bm25_rank.to_string(),
            );
        }
        compare_bits(
            failures,
            ulp_flips,
            case_id,
            field("score"),
            &expected.score_bits,
            actual.score,
        );
    }
}

/// `eq_f64_bits` (§1.0 layer S); a difference inside `eq_f64` is an `ulp_flip`
/// and still fails the gate.
fn compare_bits(
    failures: &mut Vec<Failure>,
    ulp_flips: &mut Vec<serde_json::Value>,
    case_id: &str,
    path: String,
    expected_bits: &str,
    actual: f64,
) {
    let Some(expected) = bits_to_f64(expected_bits) else {
        push_gate_failure(
            failures,
            case_id,
            path,
            expected_bits.to_owned(),
            "unparseable golden bits".to_owned(),
        );
        return;
    };
    if actual.to_bits() == expected.to_bits() {
        return;
    }
    let delta = actual - expected;
    if failures.len() < MAX_FAILURES {
        failures.push(Failure {
            case_id: case_id.to_owned(),
            path: path.clone(),
            expected: format!("{expected_bits} ({expected:e})"),
            actual: format!("{:016x} ({actual:e})", actual.to_bits()),
            delta: Some(delta),
        });
    }
    if within_tolerance(expected, actual) {
        ulp_flips.push(serde_json::json!({
            "case_id": case_id,
            "path": path,
            "expected": expected_bits,
            "actual": format!("{:016x}", actual.to_bits()),
            "delta": delta,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::support::{
        assert_entries, assert_failures, decompressed, first_char_replaced, golden_path,
        golden_with, gzip, opened, options_on, recorded, Recorded, Seeded,
    };
    use crate::verify::values::hex_bits;

    /// `ulp_flips` is exactly `wanted`.
    fn assert_flips(ulp_flips: &[serde_json::Value], wanted: &[Recorded], case: &str) {
        fn field(flip: &serde_json::Value, name: &str) -> String {
            flip[name]
                .as_str()
                .unwrap_or_else(|| panic!("a {name}"))
                .to_owned()
        }
        let shown: Vec<Recorded> = ulp_flips
            .iter()
            .map(|flip| Recorded {
                case_id: field(flip, "case_id"),
                path: field(flip, "path"),
                expected: field(flip, "expected"),
                actual: field(flip, "actual"),
            })
            .collect();
        assert_entries(&shown, wanted, case);
    }

    /// One seeded divergence of a golden record (`Seed` is `sag2_index`'s).
    type Divergence = fn(&mut serde_json::Value) -> Seeded;

    /// The unperturbed record records nothing; every seeded divergence
    /// records exactly what its seed says.
    fn assert_seeded(
        committed: &serde_json::Value,
        compared: impl Fn(&serde_json::Value) -> (Vec<Failure>, Vec<serde_json::Value>),
        cases: &[(&str, Divergence)],
    ) {
        let (failures, ulp_flips) = compared(committed);
        assert_failures(&failures, &[], "the unperturbed record");
        assert_flips(&ulp_flips, &[], "the unperturbed record");
        for (name, seed) in cases {
            let mut record = committed.clone();
            let wanted = seed(&mut record);
            let (failures, ulp_flips) = compared(&record);
            assert_failures(&failures, &wanted.failures, name);
            assert_flips(&ulp_flips, &wanted.ulp_flips, name);
        }
    }

    /// `bits`, the golden's little-endian `struct.pack('<d')` hex, as the
    /// integer bit pattern a report's `actual` column shows.
    fn bit_pattern(bits: &str) -> String {
        format!(
            "{:016x}",
            bits_to_f64(bits).expect("16 hex digits").to_bits()
        )
    }

    /// `bits` with its sign flipped: a difference far outside `eq_f64`.
    fn sign_flipped(bits: &str) -> String {
        hex_bits(-bits_to_f64(bits).expect("16 hex digits"))
    }

    /// `bits` one unit in the last place up: inside `eq_f64`, an ulp flip.
    fn next_ulp(bits: &str) -> String {
        hex_bits(bits_to_f64(bits).expect("16 hex digits").next_up())
    }

    /// The value at a record path such as `queries[0].selected[1].bm25_rank`.
    fn at<'value>(
        value: &'value mut serde_json::Value,
        path: &str,
    ) -> &'value mut serde_json::Value {
        let mut current = value;
        for step in path.split('.') {
            let (name, indices) = step
                .split_once('[')
                .map_or((step, ""), |(name, rest)| (name, rest));
            current = &mut current[name];
            for index in indices
                .trim_end_matches(']')
                .split("][")
                .filter(|index| !index.is_empty())
            {
                current = &mut current[index.parse::<usize>().expect("an array index")];
            }
        }
        current
    }

    /// How a test changes one field of a golden record.
    #[derive(Clone, Copy)]
    enum Change {
        /// An id, a rank or a count, moved by this much.
        Count(i64),
        /// A string compared byte for byte: its first character replaced.
        FirstChar,
        /// `kind`, set to the other expansion kind.
        Kind,
        /// An `f64`'s 16 hex digits with the sign flipped: outside `eq_f64`.
        SignFlip,
        /// An `f64`'s 16 hex digits one unit in the last place away: inside `eq_f64`.
        NextUlp,
        /// A record list without its last record.
        Missing,
        /// A record list with its last record twice.
        Extra,
    }

    /// Change the field of `record` at `path` (a record path such as
    /// `term_scores[0].term_frequency`) and return the failure the comparator
    /// must record for it: the field's `path` (a `*_bits` field is reported
    /// without its suffix), `expected` showing the golden's new value and
    /// `actual` the value the index still produces.
    fn altered(record: &mut serde_json::Value, path: &str, change: Change) -> Recorded {
        let shown = |text: &str| text.chars().take(7).collect::<String>();
        let (path, expected, actual) = {
            let field = at(record, path);
            match change {
                Change::Count(by) => {
                    let committed = field.as_i64().expect("an integer");
                    *field = serde_json::json!(committed + by);
                    (
                        path.to_owned(),
                        (committed + by).to_string(),
                        committed.to_string(),
                    )
                }
                Change::FirstChar => {
                    let committed = field.as_str().expect("a string").to_owned();
                    let changed = first_char_replaced(&committed);
                    *field = serde_json::json!(changed);
                    (path.to_owned(), shown(&changed), shown(&committed))
                }
                Change::Kind => {
                    let committed = field.as_str().expect("a kind").to_owned();
                    let other = if committed == "word" {
                        "name_phrase"
                    } else {
                        "word"
                    };
                    *field = serde_json::json!(other);
                    (path.to_owned(), other.to_owned(), committed)
                }
                Change::SignFlip | Change::NextUlp => {
                    let committed = field.as_str().expect("16 hex digits").to_owned();
                    let changed = match change {
                        Change::SignFlip => sign_flipped(&committed),
                        _ => next_ulp(&committed),
                    };
                    *field = serde_json::json!(changed);
                    (
                        path.strip_suffix("_bits").unwrap_or(path).to_owned(),
                        changed,
                        bit_pattern(&committed),
                    )
                }
                Change::Missing | Change::Extra => {
                    let list = field.as_array_mut().expect("a record list");
                    let committed = list.len();
                    if matches!(change, Change::Missing) {
                        list.pop();
                    } else {
                        let last = list.last().cloned().expect("a record");
                        list.push(last);
                    }
                    (
                        format!("{path}.len"),
                        list.len().to_string(),
                        committed.to_string(),
                    )
                }
            }
        };
        recorded(
            record["case_id"].as_str().expect("a case id"),
            path,
            expected,
            actual,
        )
    }

    /// The sort-key golden at the smallest size `gate_b_sortkeys` compares in
    /// full.  The vocabulary stays whole, because a term's rank is its
    /// position in the complete sorted order; `sk_cp.bin.gz` and
    /// `sk_pairs.bin.gz` keep their first `SORTKEY_PREFIX` records behind a
    /// rewritten count, and the manifest's counts say the same.
    const SORTKEY_PREFIX: usize = 256;

    #[derive(Clone)]
    struct SortkeysFiles {
        vocab: Vec<String>,
        codepoints: Vec<u8>,
        pairs: Vec<u8>,
    }

    /// Byte offset of code point `cp`'s record in `sk_cp` data: the magic,
    /// the count, then `len:u8 + weights:[u16le;len]` per code point.
    fn codepoint_at(data: &[u8], cp: usize) -> usize {
        let mut offset = 12;
        for _ in 0..cp {
            offset += 1 + 2 * usize::from(data[offset]);
        }
        offset
    }

    /// The sort-key weights `sk_cp` data records for the code point whose
    /// record starts at `at`.
    fn weights_at(data: &[u8], at: usize) -> Vec<u32> {
        (0..usize::from(data[at]))
            .map(|index| {
                let from = at + 1 + 2 * index;
                u32::from(u16::from_le_bytes(
                    data[from..from + 2].try_into().expect("a weight"),
                ))
            })
            .collect()
    }

    /// One `sk_vocab.jsonl` line, parsed.
    fn vocab_line(line: &str) -> serde_json::Value {
        serde_json::from_str(line).expect("a sk_vocab line")
    }

    /// The two terms pair `index` of `sk_pairs` data compares: two code
    /// points (kind 0) or two vocabulary lines (kind 1).
    fn pair_terms(data: &[u8], vocab: &[String], index: usize) -> (String, String) {
        let base = 12 + index * 10;
        let side = |offset: usize| {
            u32::from_le_bytes(
                data[base + offset..base + offset + 4]
                    .try_into()
                    .expect("a pair side"),
            )
        };
        if data[base] == 0 {
            let character = |offset: usize| {
                char::from_u32(side(offset))
                    .expect("a scalar value")
                    .to_string()
            };
            (character(1), character(5))
        } else {
            let term = |offset: usize| {
                vocab_line(&vocab[side(offset) as usize])["term"]
                    .as_str()
                    .expect("a term")
                    .to_owned()
            };
            (term(1), term(5))
        }
    }

    /// The sort-key golden at `SORTKEY_PREFIX`: the whole vocabulary and the
    /// first records of the two binary files, each behind its rewritten count.
    fn sortkeys_files() -> SortkeysFiles {
        let mut codepoints = decompressed("sk_cp.bin.gz");
        let end = codepoint_at(&codepoints, SORTKEY_PREFIX);
        codepoints.truncate(end);
        let mut pairs = decompressed("sk_pairs.bin.gz");
        pairs.truncate(12 + 10 * SORTKEY_PREFIX);
        for data in [&mut codepoints, &mut pairs] {
            data[8..12].copy_from_slice(&(SORTKEY_PREFIX as u32).to_le_bytes());
        }
        SortkeysFiles {
            vocab: fs::read_to_string(golden_path("sk_vocab.jsonl"))
                .expect("sk_vocab.jsonl")
                .lines()
                .map(str::to_owned)
                .collect(),
            codepoints,
            pairs,
        }
    }

    /// `gate_b_sortkeys` over `files`: the failures it records and the
    /// report's `sortkeys` section.
    fn sortkeys_compared(files: &SortkeysFiles) -> (Vec<Failure>, serde_json::Value) {
        let records = |data: &[u8]| {
            u32::from_le_bytes(data[8..12].try_into().expect("a record count")) as usize
        };
        let vocab = format!("{}\n", files.vocab.join("\n"));
        let root = tempfile::tempdir().expect("sortkeys golden directory");
        let (golden, manifest) = golden_with(
            root.path(),
            &[
                ("sk_vocab.jsonl", vocab.as_bytes()),
                ("sk_cp.bin.gz", gzip(&files.codepoints).as_slice()),
                ("sk_pairs.bin.gz", gzip(&files.pairs).as_slice()),
            ],
            |manifest| {
                manifest["sortkeys"]["codepoints"]["codepoints"] =
                    serde_json::json!(records(&files.codepoints));
                manifest["sortkeys"]["pairs"]["pairs"] = serde_json::json!(records(&files.pairs));
            },
        );
        let mut failures = Vec::new();
        let section = gate_b_sortkeys(
            &options_on(golden, root.path()),
            manifest.sortkeys.as_ref().expect("the sortkeys section"),
            &mut failures,
        )
        .expect("gate_b_sortkeys");
        (failures, section)
    }

    #[test]
    fn gate_b_sortkeys_records_each_seeded_difference() {
        fn key_of(line: &str) -> Vec<u32> {
            serde_json::from_value(vocab_line(line)["key"].clone()).expect("sort-key weights")
        }
        let committed = sortkeys_files();
        let (failures, section) = sortkeys_compared(&committed);
        assert_failures(&failures, &[], "the unperturbed records");
        assert_eq!(section["passed"], true, "{section}");

        type Seed = fn(&mut SortkeysFiles) -> Vec<Recorded>;
        let cases: Vec<(&str, Seed)> = vec![
            ("a changed sort-key weight of a term", |files| {
                let at = files
                    .vocab
                    .iter()
                    .position(|line| key_of(line).len() >= 2)
                    .expect("a term with two weights");
                let mut line = vocab_line(&files.vocab[at]);
                let mut changed = key_of(&files.vocab[at]);
                let golden = key_of(&files.vocab[at]);
                changed[1] += 1;
                line["key"] = serde_json::json!(changed);
                files.vocab[at] = line.to_string();
                vec![recorded(
                    format!("sortkey/vocab/{}", line["term"].as_str().expect("a term")),
                    "key",
                    format!("{changed:?}"),
                    format!("{golden:?}"),
                )]
            }),
            (
                "two terms that trade places in the expected order",
                |files| {
                    let at = |rank: u64| {
                        files
                            .vocab
                            .iter()
                            .position(|line| vocab_line(line)["rank"] == rank)
                            .expect("a term of that rank")
                    };
                    let (first, second) = (at(0), at(1));
                    let (mut first_line, mut second_line) = (
                        vocab_line(&files.vocab[first]),
                        vocab_line(&files.vocab[second]),
                    );
                    let term = |line: &serde_json::Value| {
                        line["term"].as_str().expect("a term").to_owned()
                    };
                    let (first_term, second_term) = (term(&first_line), term(&second_line));
                    first_line["rank"] = serde_json::json!(1);
                    second_line["rank"] = serde_json::json!(0);
                    files.vocab[first] = first_line.to_string();
                    files.vocab[second] = second_line.to_string();
                    vec![
                        recorded(
                            "sortkey/vocab/order",
                            "position 0",
                            &second_term,
                            &first_term,
                        ),
                        recorded("sortkey/vocab/order", "position 1", first_term, second_term),
                    ]
                },
            ),
            ("a changed sort-key weight of a code point", |files| {
                // The first code point whose key has two weights (U+0041 `A`).
                let cp = (0..SORTKEY_PREFIX)
                    .find(|cp| {
                        let at = codepoint_at(&files.codepoints, *cp);
                        weights_at(&files.codepoints, at).len() >= 2
                    })
                    .expect("a code point with two weights");
                let at = codepoint_at(&files.codepoints, cp);
                let golden = weights_at(&files.codepoints, at);
                files.codepoints[at + 3] ^= 1;
                let changed = weights_at(&files.codepoints, at);
                vec![recorded(
                    "sortkey/codepoints",
                    format!("U+{cp:04X}"),
                    format!("{changed:?}"),
                    format!("{golden:?}"),
                )]
            }),
            ("a changed comparison sign", |files| {
                let (left, right) = pair_terms(&files.pairs, &files.vocab, 0);
                let golden = files.pairs[12 + 9] as i8;
                let changed = if golden == 0 { 1 } else { -golden };
                files.pairs[12 + 9] = changed as u8;
                vec![recorded(
                    "sortkey/pairs",
                    "pair 0",
                    format!("{changed} ({left:?} vs {right:?})"),
                    golden.to_string(),
                )]
            }),
        ];
        for (name, seed) in cases {
            let mut files = committed.clone();
            let wanted = seed(&mut files);
            let (failures, section) = sortkeys_compared(&files);
            assert_failures(&failures, &wanted, name);
            assert_eq!(section["passed"], false, "{name}: {section}");
        }
    }

    /// The `expansion.jsonl` records of the smallest fixture of each stage,
    /// so `expansion`, `retrieve` and `repair` all stay covered behind two
    /// small indexes.
    fn expansion_records() -> Vec<serde_json::Value> {
        let records: Vec<serde_json::Value> = fs::read_to_string(golden_path("expansion.jsonl"))
            .expect("expansion.jsonl")
            .lines()
            .map(|line| serde_json::from_str(line).expect("an expansion record"))
            .collect();
        let smallest_fixture = |stage: &str| {
            let mut per_fixture: BTreeMap<&str, usize> = BTreeMap::new();
            for record in &records {
                if record["stage"] == stage {
                    *per_fixture
                        .entry(record["fixture"].as_str().expect("a fixture"))
                        .or_default() += 1;
                }
            }
            per_fixture
                .into_iter()
                .min_by_key(|(_, records)| *records)
                .expect("a fixture per stage")
                .0
                .to_owned()
        };
        let kept: BTreeSet<String> = ["expansion", "retrieve", "repair"]
            .map(smallest_fixture)
            .into_iter()
            .collect();
        records
            .into_iter()
            .filter(|record| kept.contains(record["fixture"].as_str().expect("a fixture")))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        not(all(target_os = "linux", target_env = "gnu")),
        ignore = "the golden's `log`-derived score bits are the certification host's; \
                  another libm lands one ULP away and the comparator records it"
    )]
    fn gate_b_expansion_records_each_seeded_difference() {
        let records = expansion_records();
        let root = tempfile::tempdir().expect("expansion golden directory");
        fs::create_dir_all(root.path().join("golden")).expect("golden directory");
        std::os::unix::fs::symlink(
            golden_path("indexes"),
            root.path().join("golden").join("indexes"),
        )
        .expect("symlink the reference indexes");
        // The file under test holds every record, `record` in place of the
        // committed record it grew from.
        let compared = |record: &serde_json::Value| {
            let lines: Vec<String> = records
                .iter()
                .map(|committed| {
                    if committed["case_id"] == record["case_id"] {
                        record.to_string()
                    } else {
                        committed.to_string()
                    }
                })
                .collect();
            let text = format!("{}\n", lines.join("\n"));
            let (golden, manifest) = golden_with(
                root.path(),
                &[("expansion.jsonl", text.as_bytes())],
                |manifest| {
                    manifest["expansion"]["fixtures"]
                        .as_array_mut()
                        .expect("expansion fixtures")
                        .retain(|fixture| {
                            records
                                .iter()
                                .any(|record| record["fixture"] == fixture["fixture"])
                        });
                    manifest["expansion"]["cases"] = serde_json::json!(records.len());
                },
            );
            let mut failures = Vec::new();
            let mut ulp_flips = Vec::new();
            let section = gate_b_expansion(
                &options_on(golden, root.path()),
                &manifest,
                &mut failures,
                &mut ulp_flips,
            )
            .expect("gate_b_expansion");
            // The section counts as failed exactly the records that recorded
            // something, and passes only when nothing did.
            let failed = serde_json::json!(usize::from(!failures.is_empty()));
            assert_eq!(section["failed"], failed, "{section}");
            let passed = failures.is_empty() && ulp_flips.is_empty();
            assert_eq!(section["passed"], passed, "{section}");
            (failures, ulp_flips)
        };
        let first = |stage: &str| {
            records
                .iter()
                .find(|record| record["stage"] == stage)
                .expect("a record per stage")
                .clone()
        };
        assert_seeded(
            &first("expansion"),
            compared,
            &[
                ("a changed term", |record| {
                    altered(record, "terms[0]", Change::FirstChar).into()
                }),
                ("a changed term frequency", |record| {
                    altered(record, "term_scores[0].term_frequency", Change::Count(1)).into()
                }),
                ("a changed score outside eq_f64", |record| {
                    altered(record, "term_scores[0].score_bits", Change::SignFlip).into()
                }),
                ("a score one ulp away", |record| {
                    ulp_flip(record, "term_scores[0].score_bits")
                }),
                ("a changed query rank", |record| {
                    altered(record, "queries[0].term_rank", Change::Count(1)).into()
                }),
                ("a changed hit id", |record| {
                    altered(record, "hits[0].id", Change::Count(1)).into()
                }),
            ],
        );
        assert_seeded(
            &first("retrieve"),
            compared,
            &[("a changed retrieved count", |record| {
                altered(record, "queries[0].retrieved_count", Change::Count(1)).into()
            })],
        );
        assert_seeded(
            &first("repair"),
            compared,
            &[("a changed repaired text", |record| {
                altered(record, "repaired", Change::FirstChar).into()
            })],
        );
    }

    /// A score one unit in the last place away: inside `eq_f64`, so
    /// `ulp_flips` records it as well as `failures`.
    fn ulp_flip(record: &mut serde_json::Value, path: &str) -> Seeded {
        let flip = altered(record, path, Change::NextUlp);
        Seeded {
            failures: vec![flip.clone()],
            ulp_flips: vec![flip],
        }
    }

    /// What the gate replays for one `expansion` record: the record as JSON,
    /// and `expansion_terms` and `retrieve_expansion` on the committed
    /// reference index of its fixture.
    struct Replay {
        record: serde_json::Value,
        terms: Vec<ExpansionTerm>,
        hits: Vec<sag2_index::ExpansionHit>,
        queries: Vec<ExpansionQuery>,
    }

    /// The replay of the first `expansion` record of the fixture with the
    /// fewest.  The index lives as long as the returned directory.
    fn replayed() -> (tempfile::TempDir, Replay) {
        let record = expansion_records()
            .into_iter()
            .find(|record| record["stage"] == "expansion")
            .expect("an expansion record");
        let line: ExpansionLine =
            serde_json::from_value(record.clone()).expect("an expansion record");
        let (directory, index) = opened(&line.fixture);
        let seeds: Vec<Seed> = line
            .seeds
            .iter()
            .map(|seed| Seed {
                document_id: seed.document_id,
                jev_score: seed.jev_score,
                content: seed.content.clone(),
            })
            .collect();
        let excluded: BTreeSet<i64> = line.excluded.iter().copied().collect();
        let terms = index
            .expansion_terms(
                line.query.as_deref().expect("a query"),
                &seeds,
                line.term_limit.expect("a term limit"),
            )
            .map_err(|error| format!("{error}"))
            .expect("expansion_terms");
        let (hits, queries) = index
            .retrieve_expansion(
                line.expression.as_deref().expect("an expression"),
                &terms,
                &excluded,
                line.limit.expect("a limit"),
            )
            .map_err(|error| format!("{error}"))
            .expect("retrieve_expansion");
        (
            directory,
            Replay {
                record,
                terms,
                hits,
                queries,
            },
        )
    }

    #[test]
    fn compare_term_scores_records_each_seeded_difference() {
        let (_directory, replay) = replayed();
        let compared = |record: &serde_json::Value| {
            let line: ExpansionLine =
                serde_json::from_value(record.clone()).expect("an expansion record");
            let mut failures = Vec::new();
            let mut ulp_flips = Vec::new();
            compare_term_scores(
                &mut failures,
                &mut ulp_flips,
                &line.case_id,
                &line.term_scores,
                &replay.terms,
            );
            (failures, ulp_flips)
        };
        let cases: &[(&str, Divergence)] = &[
            ("a changed term", |record| {
                altered(record, "term_scores[0].term", Change::FirstChar).into()
            }),
            ("a changed kind", |record| {
                altered(record, "term_scores[0].kind", Change::Kind).into()
            }),
            ("a changed name", |record| {
                altered(record, "term_scores[0].name", Change::FirstChar).into()
            }),
            ("a changed term frequency", |record| {
                altered(record, "term_scores[0].term_frequency", Change::Count(1)).into()
            }),
            ("a changed document frequency", |record| {
                altered(
                    record,
                    "term_scores[0].document_frequency",
                    Change::Count(1),
                )
                .into()
            }),
            ("a changed seed document", |record| {
                altered(record, "term_scores[0].seed_document_id", Change::Count(1)).into()
            }),
            ("a changed score outside eq_f64", |record| {
                altered(record, "term_scores[0].score_bits", Change::SignFlip).into()
            }),
            ("a changed unweighted score outside eq_f64", |record| {
                altered(
                    record,
                    "term_scores[0].unweighted_score_bits",
                    Change::SignFlip,
                )
                .into()
            }),
            ("a changed seed weight outside eq_f64", |record| {
                altered(record, "term_scores[0].seed_weight_bits", Change::SignFlip).into()
            }),
            ("a changed seed jev score outside eq_f64", |record| {
                altered(
                    record,
                    "term_scores[0].seed_jev_score_bits",
                    Change::SignFlip,
                )
                .into()
            }),
            ("a changed query context score outside eq_f64", |record| {
                altered(
                    record,
                    "term_scores[0].query_context_score_bits",
                    Change::SignFlip,
                )
                .into()
            }),
            ("a score one ulp away", |record| {
                ulp_flip(record, "term_scores[0].score_bits")
            }),
            ("a missing record", |record| {
                altered(record, "term_scores", Change::Missing).into()
            }),
            ("an unexpected extra record", |record| {
                altered(record, "term_scores", Change::Extra).into()
            }),
        ];
        assert_seeded(&replay.record, compared, cases);
    }

    #[test]
    #[cfg_attr(
        not(all(target_os = "linux", target_env = "gnu")),
        ignore = "the golden's `log`-derived score bits are the certification host's; \
                  another libm lands one ULP away and the comparator records it"
    )]
    fn compare_queries_records_each_seeded_difference() {
        let (_directory, replay) = replayed();
        let compared = |record: &serde_json::Value| {
            let line: ExpansionLine =
                serde_json::from_value(record.clone()).expect("an expansion record");
            let mut failures = Vec::new();
            let mut ulp_flips = Vec::new();
            compare_queries(
                &mut failures,
                &mut ulp_flips,
                &line.case_id,
                &line.queries,
                &replay.queries,
            );
            (failures, ulp_flips)
        };
        let cases: &[(&str, Divergence)] = &[
            ("a changed term", |record| {
                altered(record, "queries[0].term", Change::FirstChar).into()
            }),
            ("a changed kind", |record| {
                altered(record, "queries[0].kind", Change::Kind).into()
            }),
            ("a changed match expression", |record| {
                altered(record, "queries[0].match_expression", Change::FirstChar).into()
            }),
            ("a changed ranking expression", |record| {
                altered(record, "queries[0].ranking_expression", Change::FirstChar).into()
            }),
            ("a changed term rank", |record| {
                altered(record, "queries[0].term_rank", Change::Count(1)).into()
            }),
            ("a changed retrieved count", |record| {
                altered(record, "queries[0].retrieved_count", Change::Count(1)).into()
            }),
            ("a missing selected document", |record| {
                altered(record, "queries[0].selected", Change::Missing).into()
            }),
            ("an unexpected extra selected document", |record| {
                altered(record, "queries[0].selected", Change::Extra).into()
            }),
            ("a changed selected document", |record| {
                altered(
                    record,
                    "queries[0].selected[0].document_id",
                    Change::Count(1),
                )
                .into()
            }),
            ("a changed selected rank", |record| {
                altered(record, "queries[0].selected[0].bm25_rank", Change::Count(1)).into()
            }),
            ("a changed bm25 score outside eq_f64", |record| {
                altered(
                    record,
                    "queries[0].selected[0].bm25_score_bits",
                    Change::SignFlip,
                )
                .into()
            }),
            ("a bm25 score one ulp away", |record| {
                ulp_flip(record, "queries[0].selected[0].bm25_score_bits")
            }),
            ("a missing query", |record| {
                altered(record, "queries", Change::Missing).into()
            }),
            ("an unexpected extra query", |record| {
                altered(record, "queries", Change::Extra).into()
            }),
        ];
        assert_seeded(&replay.record, compared, cases);
    }

    #[test]
    #[cfg_attr(
        not(all(target_os = "linux", target_env = "gnu")),
        ignore = "the golden's `log`-derived score bits are the certification host's; \
                  another libm lands one ULP away and the comparator records it"
    )]
    fn compare_expansion_hits_records_each_seeded_difference() {
        let (_directory, replay) = replayed();
        let compared = |record: &serde_json::Value| {
            let line: ExpansionLine =
                serde_json::from_value(record.clone()).expect("an expansion record");
            let mut failures = Vec::new();
            let mut ulp_flips = Vec::new();
            compare_expansion_hits(
                &mut failures,
                &mut ulp_flips,
                &line.case_id,
                &line.hits,
                &replay.hits,
            );
            (failures, ulp_flips)
        };
        let cases: &[(&str, Divergence)] = &[
            ("a changed id", |record| {
                altered(record, "hits[0].id", Change::Count(1)).into()
            }),
            ("a changed document id", |record| {
                altered(record, "hits[0].document_id", Change::Count(1)).into()
            }),
            ("a changed expansion term", |record| {
                altered(record, "hits[0].expansion_term", Change::FirstChar).into()
            }),
            ("a changed expansion term rank", |record| {
                altered(record, "hits[0].expansion_term_rank", Change::Count(1)).into()
            }),
            ("a changed expansion bm25 rank", |record| {
                altered(record, "hits[0].expansion_bm25_rank", Change::Count(1)).into()
            }),
            ("a changed score outside eq_f64", |record| {
                altered(record, "hits[0].score_bits", Change::SignFlip).into()
            }),
            ("a score one ulp away", |record| {
                ulp_flip(record, "hits[0].score_bits")
            }),
            ("a missing hit", |record| {
                altered(record, "hits", Change::Missing).into()
            }),
            ("an unexpected extra hit", |record| {
                altered(record, "hits", Change::Extra).into()
            }),
        ];
        assert_seeded(&replay.record, compared, cases);
    }
}
