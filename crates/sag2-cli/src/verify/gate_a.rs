//! Gate A: replay the retrieved hits (design §1.1).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::ExitCode;

use sag2_index::{open_readonly, CorpusIndex, Profile, QueryError, QueryOptions};

use super::manifest::Case;
use super::preflight::{preflight, verify_manifest_files, SQLITE_ALLOWLIST};
use super::report::{failures_empty, write_report, Failure, MAX_FAILURES};
use super::values::{bits_to_f64, display_text, serialise_spans, sha256_hex, within_tolerance};
use super::Options;

pub(super) fn run_gate_a(options: &Options) -> Result<ExitCode, String> {
    let manifest = preflight(options)?;
    let runtime_sqlite = sag2_index::sqlite_version();
    verify_manifest_files(options, &manifest, &["retrieve.jsonl", "index_dump.jsonl"])?;

    let signatures = dump_signatures(options)?;
    for fixture in &manifest.fixtures {
        match signatures.get(&fixture.fixture) {
            Some(signature) if signature == &fixture.signature => {}
            _ => {
                return Err(format!(
                    "golden inconsistency: manifest/index_dump signatures differ for {}",
                    fixture.fixture
                ))
            }
        }
    }

    let mut cases = read_cases(options)?;
    if let Some(filter) = &options.filter {
        cases.retain(|case| case.case_id.contains(filter.as_str()));
    }
    if cases.is_empty() {
        return Err(format!(
            "no Gate A cases selected from {}",
            options.golden.join("retrieve.jsonl").display()
        ));
    }

    // Design §7.3: Gate A may replay against indexes built by this crate
    // (`--index-dir`) instead of the Python reference bytes.  There is never a
    // silent fallback: a fixture missing from `--index-dir` is a tooling
    // failure, and the report records the bytes each case actually ran against.
    let index_directory = options
        .index_dir
        .clone()
        .unwrap_or_else(|| options.golden.join("indexes"));
    let mut indexes: BTreeMap<String, CorpusIndex> = BTreeMap::new();
    let mut index_provenance: Vec<serde_json::Value> = Vec::new();
    for fixture in &manifest.fixtures {
        if !cases.iter().any(|case| case.fixture == fixture.fixture) {
            continue;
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
        // The reference bytes must match the manifest exactly; a rebuild
        // legitimately differs, so its digest is recorded as provenance.
        if options.index_dir.is_none() && !manifest_verified {
            return Err(match &fixture.index_sha256 {
                Some(_) => format!("{} does not match the manifest sha256", fixture.index),
                None => format!(
                    "{} is used by Gate A but has no manifest sha256",
                    fixture.index
                ),
            });
        }
        fs::create_dir_all(&options.cache)
            .map_err(|error| format!("cannot create {}: {error}", options.cache.display()))?;
        let cached = options.cache.join(&fixture.index);
        fs::write(&cached, &bytes)
            .map_err(|error| format!("cannot write {}: {error}", cached.display()))?;
        let signature = signatures[&fixture.fixture].clone();
        let index = open_readonly(
            &cached,
            &signature,
            Profile::Sag2ZhV1,
            QueryOptions::default(),
        )
        .map_err(|error| format!("cannot open fixture {}: {error}", fixture.fixture))?;
        if index.statistics().total as usize != fixture.chunks {
            return Err(format!(
                "fixture {} holds {} chunks, manifest says {}",
                fixture.fixture,
                index.statistics().total,
                fixture.chunks
            ));
        }
        index_provenance.push(serde_json::json!({
            "fixture": fixture.fixture,
            "path": source.display().to_string(),
            "sha256": digest,
            "manifest_sha256": fixture.index_sha256,
            "manifest_verified": manifest_verified,
        }));
        indexes.insert(fixture.fixture.clone(), index);
    }
    let verified = index_provenance
        .iter()
        .filter(|entry| entry["manifest_verified"] == serde_json::Value::Bool(true))
        .count();
    println!(
        "indexes: {} ({} fixtures, {verified}/{} match the manifest sha256)",
        index_directory.display(),
        index_provenance.len(),
        index_provenance.len()
    );

    let mut failures: Vec<Failure> = Vec::new();
    let mut ulp_flips: Vec<serde_json::Value> = Vec::new();
    let mut per_fixture: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for case in &cases {
        let index = indexes
            .get(&case.fixture)
            .ok_or_else(|| format!("fixture {} was not opened", case.fixture))?;
        let excluded: BTreeSet<i64> = case.excluded.iter().copied().collect();
        let hits = index.retrieve(
            &case.expression,
            &excluded,
            case.limit,
            case.term.as_deref(),
        );
        let passed = check(case, hits, &mut failures, &mut ulp_flips);
        let entry = per_fixture.entry(case.fixture.clone()).or_insert((0, 0));
        entry.0 += 1;
        if passed {
            entry.1 += 1;
        }
    }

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
    let passed = per_fixture
        .values()
        .map(|(_, passed)| passed)
        .sum::<usize>();
    println!(
        "gate A: {} cases, {} passed, {} failed, {} ulp_flips",
        cases.len(),
        passed,
        cases.len() - passed,
        ulp_flips.len()
    );
    if !failures.is_empty() {
        for failure in failures.iter().take(10) {
            println!(
                "  {} {}: expected {}, got {}{}",
                failure.case_id,
                failure.path,
                failure.expected,
                failure.actual,
                failure
                    .delta
                    .map(|delta| format!(" (delta {delta:e})"))
                    .unwrap_or_default()
            );
        }
    }

    let report = serde_json::json!({
        "golden": {
            "dir": options.golden.display().to_string(),
            "generated_by": format!("export_golden.py@{}", manifest.generator_version),
            "python": manifest.python,
            "sqlite": manifest.sqlite,
            "runtime_sqlite": runtime_sqlite,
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
        "gates": {"A": {
            "cases": cases.len(),
            "passed": passed,
            "failed": cases.len() - passed,
            "ulp_flips": ulp_flips.len(),
            "indexes": {
                "dir": index_directory.display().to_string(),
                "source": if options.index_dir.is_some() { "index_dir" } else { "golden" },
                "fixtures": index_provenance,
            },
            "fixtures": per_fixture.iter().map(|(fixture, (total, passed))| {
                serde_json::json!({"fixture": fixture, "cases": total, "passed": passed})
            }).collect::<Vec<_>>(),
        }},
        "excluded_fields": [],
        "excluded_checks": ["db_physical_bytes"],
        "failures": failures,
        "ulp_flips": ulp_flips,
        "unsupported": [],
    });
    write_report(&options.report, &report);

    Ok(if failures_empty(&report) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

/// Compares one case and returns whether it passed.
///
/// The verdict counts every difference, also once `failures` is full: the
/// `MAX_FAILURES` cap limits storage only, so a failing case is never reported
/// as passed because earlier cases filled the store. Whichever path it takes,
/// `check` leaves at most `MAX_FAILURES` entries in `failures`.
fn check(
    case: &Case,
    hits: Result<Vec<sag2_index::Hit>, QueryError>,
    failures: &mut Vec<Failure>,
    ulp_flips: &mut Vec<serde_json::Value>,
) -> bool {
    let passed = compare_case(case, hits, failures, ulp_flips);
    failures.truncate(MAX_FAILURES);
    passed
}

/// The comparison behind [`check`], without the storage cap: it may leave more
/// than `MAX_FAILURES` entries in `failures` for [`check`] to trim.
fn compare_case(
    case: &Case,
    hits: Result<Vec<sag2_index::Hit>, QueryError>,
    failures: &mut Vec<Failure>,
    ulp_flips: &mut Vec<serde_json::Value>,
) -> bool {
    let before = failures.len();
    let hits = match (hits, &case.error) {
        (Err(_), Some(_)) => return true,
        (Err(error), None) => {
            push_failure(
                failures,
                case,
                "retrieve",
                "results".into(),
                format!("error: {error}"),
                None,
            );
            return false;
        }
        (Ok(hits), Some(_)) => {
            push_failure(
                failures,
                case,
                "retrieve",
                "error".into(),
                format!("{} hits", hits.len()),
                None,
            );
            return false;
        }
        (Ok(hits), None) => hits,
    };

    if hits.len() != case.hits.len() {
        push_failure(
            failures,
            case,
            "length",
            format!("{} hits", case.hits.len()),
            format!("{} hits", hits.len()),
            None,
        );
    }
    for (position, expected) in case.hits.iter().enumerate() {
        let Some(actual) = hits.get(position) else {
            break;
        };
        let field = |name: &str| format!("hits[{position}].{name}");
        if actual.id != expected.id {
            push_failure(
                failures,
                case,
                field("id"),
                expected.id.to_string(),
                actual.id.to_string(),
                None,
            );
        }
        if actual.document_id != expected.document_id {
            push_failure(
                failures,
                case,
                field("document_id"),
                expected.document_id.to_string(),
                actual.document_id.to_string(),
                None,
            );
        }
        compare_text(
            failures,
            case,
            &field("title"),
            &expected.title,
            &actual.title,
        );
        compare_text(
            failures,
            case,
            &field("heading"),
            &expected.heading,
            &actual.heading,
        );
        compare_text(
            failures,
            case,
            &field("content"),
            &expected.content,
            &actual.content,
        );
        compare_text(
            failures,
            case,
            &field("spans"),
            &expected.spans,
            &serialise_spans(&actual.spans),
        );
        if i64::from(actual.characters) != expected.characters {
            push_failure(
                failures,
                case,
                field("characters"),
                expected.characters.to_string(),
                actual.characters.to_string(),
                None,
            );
        }
        compare_text(
            failures,
            case,
            &field("source_id"),
            &expected.source_id,
            &actual.source_id,
        );

        let Some(score) = bits_to_f64(&expected.score_bits) else {
            push_failure(
                failures,
                case,
                field("score_bits"),
                expected.score_bits.clone(),
                "unparseable golden bits".into(),
                None,
            );
            continue;
        };
        if actual.score.to_bits() == score.to_bits() {
            continue;
        }
        let delta = actual.score - score;
        push_failure(
            failures,
            case,
            field("score"),
            format!("{} ({score:e})", expected.score_bits),
            format!("{:016x} ({:e})", actual.score.to_bits(), actual.score),
            Some(delta),
        );
        if within_tolerance(score, actual.score) {
            ulp_flips.push(serde_json::json!({
                "case_id": case.case_id,
                "position": position,
                "expected": expected.score_bits,
                "actual": format!("{:016x}", actual.score.to_bits()),
                "delta": delta,
            }));
        }
    }
    failures.len() == before
}

/// `eq_str` (design §1.0): the serialised form must match byte for byte.
fn compare_text(
    failures: &mut Vec<Failure>,
    case: &Case,
    path: &str,
    expected: &str,
    actual: &str,
) {
    if expected == actual {
        return;
    }
    push_failure(
        failures,
        case,
        path,
        display_text(expected),
        display_text(actual),
        None,
    );
}

/// Stores one difference without a cap; [`check`] trims `failures` back to
/// `MAX_FAILURES` once the case's verdict is taken.
fn push_failure(
    failures: &mut Vec<Failure>,
    case: &Case,
    path: impl Into<String>,
    expected: String,
    actual: String,
    delta: Option<f64>,
) {
    failures.push(Failure {
        case_id: case.case_id.clone(),
        path: path.into(),
        expected,
        actual,
        delta,
    });
}

fn dump_signatures(options: &Options) -> Result<BTreeMap<String, String>, String> {
    let path = options.golden.join("index_dump.jsonl");
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut signatures = BTreeMap::new();
    for line in text.lines() {
        let value: serde_json::Value =
            serde_json::from_str(line).map_err(|error| format!("{}: {error}", path.display()))?;
        if value["type"] == "metadata" {
            let fixture = value["fixture"]
                .as_str()
                .ok_or_else(|| format!("{} metadata row without fixture", path.display()))?;
            let signature = value["signature"]
                .as_str()
                .ok_or_else(|| format!("{} metadata row without signature", path.display()))?;
            signatures.insert(fixture.to_owned(), signature.to_owned());
        }
    }
    Ok(signatures)
}

fn read_cases(options: &Options) -> Result<Vec<Case>, String> {
    let path = options.golden.join("retrieve.jsonl");
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut cases = Vec::new();
    for line in text.lines() {
        let case: Case =
            serde_json::from_str(line).map_err(|error| format!("{}: {error}", path.display()))?;
        validate_case(&path, &case)?;
        cases.push(case);
    }
    Ok(cases)
}

/// The golden carries both ordered projections and the per-hit fields; they
/// must agree, or the golden itself is broken (exit 3, not a gate failure).
fn validate_case(path: &Path, case: &Case) -> Result<(), String> {
    let broken = |detail: String| format!("{}: case {} {detail}", path.display(), case.case_id);
    if case.ids.len() != case.hits.len()
        || case.document_ids.len() != case.hits.len()
        || case.scores_bits.len() != case.hits.len()
    {
        return Err(broken("has inconsistent golden arrays".to_owned()));
    }
    for (position, hit) in case.hits.iter().enumerate() {
        if hit.id != case.ids[position] {
            return Err(broken(format!("hit {position} id disagrees with ids")));
        }
        if hit.document_id != case.document_ids[position] {
            return Err(broken(format!(
                "hit {position} document_id disagrees with document_ids"
            )));
        }
        if hit.score_bits != case.scores_bits[position] {
            return Err(broken(format!(
                "hit {position} score_bits disagrees with scores_bits"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify::manifest::HitGolden;
    use crate::verify::support::{case, hit};
    use sag2_index::{Hit, QueryError};

    fn bits(value: f64) -> String {
        value
            .to_le_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn golden_hit() -> HitGolden {
        HitGolden {
            id: 1,
            document_id: 1,
            title: "Anchor".to_owned(),
            heading: "".to_owned(),
            content: "body".to_owned(),
            spans: "[[0,4]]".to_owned(),
            characters: 4,
            source_id: "0".to_owned(),
            score_bits: bits(-1.5),
        }
    }

    fn failures_for(expected: Case, actual: Vec<Hit>) -> Vec<Failure> {
        let mut failures = Vec::new();
        let mut ulp_flips = Vec::new();
        check(&expected, Ok(actual), &mut failures, &mut ulp_flips);
        assert!(ulp_flips.is_empty());
        failures
    }

    #[test]
    fn matching_materialised_fields_pass() {
        assert!(failures_for(case(vec![golden_hit()]), vec![hit()]).is_empty());
    }

    #[test]
    fn content_difference_fails_on_the_content_field() {
        let mut expected = golden_hit();
        expected.content = "other body".to_owned();
        let failures = failures_for(case(vec![expected]), vec![hit()]);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].path, "hits[0].content");
    }

    #[test]
    fn title_difference_fails_on_the_title_field() {
        let mut expected = golden_hit();
        expected.title = "Elsewhere".to_owned();
        let failures = failures_for(case(vec![expected]), vec![hit()]);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].path, "hits[0].title");
    }

    #[test]
    fn spans_difference_fails_on_the_spans_field() {
        let mut expected = golden_hit();
        expected.spans = "[[0,5]]".to_owned();
        let failures = failures_for(case(vec![expected]), vec![hit()]);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].path, "hits[0].spans");
    }

    #[test]
    fn characters_difference_fails_on_the_characters_field() {
        let mut expected = golden_hit();
        expected.characters = 5;
        let failures = failures_for(case(vec![expected]), vec![hit()]);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].path, "hits[0].characters");
    }

    #[test]
    fn a_failing_case_stays_failed_once_the_failure_store_is_full() {
        let mut expected = golden_hit();
        expected.content = "other body".to_owned();
        let failing = case(vec![expected]);
        let mut failures = Vec::new();
        let mut ulp_flips = Vec::new();
        let mut passed = 0;
        // One failing case more than the store holds.
        for _ in 0..=MAX_FAILURES {
            let actual = Ok(vec![hit()]);
            passed += usize::from(check(&failing, actual, &mut failures, &mut ulp_flips));
        }
        assert_eq!(passed, 0, "a failing case was counted as passed");
        assert_eq!(failures.len(), MAX_FAILURES);

        // Both error paths store their failure and return early. Against the
        // full store each must still fail and must leave the store at the cap.
        let unexpected_error = case(vec![golden_hit()]);
        let mut expected_error = case(Vec::new());
        expected_error.error = Some("expected by the golden".to_owned());
        for _ in 0..=MAX_FAILURES {
            let error = Err(QueryError::InvalidRankStats);
            for (shape, case, hits) in [
                ("unexpected error", &unexpected_error, error),
                ("expected error", &expected_error, Ok(vec![hit()])),
            ] {
                passed += usize::from(check(case, hits, &mut failures, &mut ulp_flips));
                assert_eq!(failures.len(), MAX_FAILURES, "{shape}: grew the store");
            }
        }
        assert_eq!(passed, 0, "an error path was counted as passed");
        assert!(ulp_flips.is_empty());
    }

    #[test]
    fn score_bit_difference_fails_on_the_score_field() {
        let mut expected = golden_hit();
        expected.score_bits = bits(-1.25);
        let failures = failures_for(case(vec![expected]), vec![hit()]);
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].path, "hits[0].score");
        assert!(failures[0].delta.is_some());
    }
}
