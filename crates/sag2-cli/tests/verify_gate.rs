//! Exit-code contract of `sag2-cli verify` (design §1.0 rules 2-3, §7.1).
//!
//! These exercise the tooling gates directly: a gate run outside the certified
//! environment, or against the wrong reference checkout, must compare nothing
//! and exit `3`; a gate run against a perturbed copy of the committed golden
//! must exit `2` and name the difference.  The comparison itself is covered by
//! the `verify` unit tests and by the committed golden replay.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Instant;

use serde_json::{json, Value};

fn reference(digest: &str) -> Value {
    json!({
        "sag2_py_sha256": digest,
        "sag2_rank_py_sha256": digest,
        "chunking_py_sha256": digest,
        "commit": "0000000000000000000000000000000000000000",
    })
}

fn write_manifest(dir: &Path, sqlite: &str, reference: Option<Value>) {
    let mut manifest = json!({
        "generator_version": "0.8.2",
        "python": "3.12.11",
        "sqlite": sqlite,
        "jieba": "0.42.1",
        "pyuca": "9.0.0",
        "unicode": "15.0.0",
        "files": [],
        "fixtures": [],
    });
    if let Some(reference) = reference {
        manifest["reference"] = reference;
    }
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).expect("serialise manifest"),
    )
    .expect("write manifest");
}

fn run_verify(golden: &Path, report: &Path, reference: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sag2-cli"));
    command
        .args(["verify", "--gate", "A", "--golden"])
        .arg(golden)
        .arg("--report")
        .arg(report);
    if let Some(reference) = reference {
        command.arg("--reference").arg(reference);
    }
    command.output().expect("run sag2-cli")
}

fn report_of(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("report")).expect("report json")
}

fn unsupported(report: &Value) -> &str {
    report["unsupported"][0]
        .as_str()
        .expect("one unsupported entry")
}

#[test]
fn sqlite_outside_the_allowlist_exits_three_without_comparing() {
    let temp = tempfile::tempdir().expect("temp dir");
    write_manifest(temp.path(), "3.45.1", Some(reference(&"00".repeat(32))));
    let report = temp.path().join("report.json");

    let output = run_verify(temp.path(), &report, None);

    assert_eq!(
        output.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = report_of(&report);
    assert!(unsupported(&report).contains("allowlist"), "{report}");
    assert!(
        report["gates"]
            .as_object()
            .is_some_and(|gates| gates.is_empty()),
        "no gate may run: {report}"
    );
}

#[test]
fn reference_digest_mismatch_exits_three() {
    let temp = tempfile::tempdir().expect("temp dir");
    let golden = temp.path().join("golden");
    fs::create_dir_all(&golden).expect("golden dir");
    write_manifest(&golden, "3.50.4", Some(reference(&"00".repeat(32))));
    let checkout = temp.path().join("reference");
    fs::create_dir_all(&checkout).expect("reference dir");
    for name in ["sag2.py", "sag2_rank.py", "chunking.py"] {
        fs::write(checkout.join(name), b"not the reference").expect("reference file");
    }
    let report = temp.path().join("report.json");

    let output = run_verify(&golden, &report, Some(&checkout));

    assert_eq!(
        output.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(unsupported(&report_of(&report)).contains("reference"));
}

#[test]
fn missing_reference_checkout_exits_three() {
    let temp = tempfile::tempdir().expect("temp dir");
    let golden = temp.path().join("golden");
    fs::create_dir_all(&golden).expect("golden dir");
    write_manifest(&golden, "3.50.4", Some(reference(&"00".repeat(32))));
    let missing = temp.path().join("absent");
    let report = temp.path().join("report.json");

    let output = run_verify(&golden, &report, Some(&missing));

    assert_eq!(output.status.code(), Some(3));
    assert!(unsupported(&report_of(&report)).contains("reference"));
}

#[test]
fn manifest_without_reference_provenance_is_rejected() {
    let temp = tempfile::tempdir().expect("temp dir");
    write_manifest(temp.path(), "3.50.4", None);
    let report = temp.path().join("report.json");

    let output = run_verify(temp.path(), &report, None);

    assert_eq!(output.status.code(), Some(3));
    assert!(unsupported(&report_of(&report)).contains("reference"));
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A Gate A golden whose only fixture index must come from `--index-dir`.
fn write_index_dir_golden(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let golden = root.join("golden");
    fs::create_dir_all(&golden).expect("golden dir");
    let (reference_dir, reference) = placeholder_reference(root);
    let signature = "[\"fixture\",2200,5,null,\"desktop-sentences-v1\",\"plain-text-default\"]";
    let case = json!({
        "case_id": "C0/index-dir",
        "fixture": "C0",
        "expression": "\"anchor\"",
        "excluded": [],
        "limit": 1,
        "term": null,
        "ids": [],
        "document_ids": [],
        "scores_bits": [],
        "hits": [],
    });
    let retrieve = format!("{case}\n");
    fs::write(golden.join("retrieve.jsonl"), &retrieve).expect("retrieve golden");
    let dump = format!(
        "{}\n",
        json!({"type": "metadata", "fixture": "C0", "signature": signature})
    );
    fs::write(golden.join("index_dump.jsonl"), &dump).expect("index dump");
    let manifest = json!({
        "generator_version": "0.8.2",
        "python": "3.12.11",
        "sqlite": "3.50.4",
        "jieba": "0.42.1",
        "pyuca": "9.0.0",
        "unicode": "15.0.0",
        "reference": reference,
        "files": [
            {
                "path": "retrieve.jsonl",
                "sha256": sha256_hex(retrieve.as_bytes()),
                "lines": 1,
            },
            {"path": "index_dump.jsonl", "sha256": sha256_hex(dump.as_bytes()), "lines": 1},
        ],
        "fixtures": [{
            "fixture": "C0",
            "index": "C0.sqlite",
            "index_sha256": "0".repeat(64),
            "chunks": 1,
            "signature": signature,
        }],
    });
    fs::write(
        golden.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).expect("manifest json"),
    )
    .expect("manifest");
    (golden, reference_dir)
}

fn run_verify_index_dir(
    golden: &Path,
    reference_dir: &Path,
    index_dir: &Path,
    report: &Path,
) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sag2-cli"))
        .args(["verify", "--gate", "A", "--golden"])
        .arg(golden)
        .arg("--report")
        .arg(report)
        .arg("--reference")
        .arg(reference_dir)
        .arg("--index-dir")
        .arg(index_dir)
        .output()
        .expect("run sag2-cli")
}

#[test]
fn gate_a_index_dir_never_falls_back_to_the_golden_indexes() {
    let temp = tempfile::tempdir().expect("temp dir");
    let (golden, reference_dir) = write_index_dir_golden(temp.path());
    let index_dir = temp.path().join("indexes");
    fs::create_dir_all(&index_dir).expect("index dir");
    let report = temp.path().join("report.json");

    let output = run_verify_index_dir(&golden, &reference_dir, &index_dir, &report);

    assert_eq!(
        output.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        unsupported(&report_of(&report)).contains("fixture C0 has no index"),
        "--index-dir must not fall back to golden/indexes: {}",
        unsupported(&report_of(&report))
    );
}

#[test]
fn gate_a_index_dir_with_a_corrupted_index_exits_three() {
    let temp = tempfile::tempdir().expect("temp dir");
    let (golden, reference_dir) = write_index_dir_golden(temp.path());
    let index_dir = temp.path().join("indexes");
    fs::create_dir_all(&index_dir).expect("index dir");
    fs::write(index_dir.join("C0.sqlite"), b"not a database").expect("corrupt index");
    let report = temp.path().join("report.json");

    let output = run_verify_index_dir(&golden, &reference_dir, &index_dir, &report);

    assert_eq!(
        output.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        unsupported(&report_of(&report)).contains("cannot open fixture C0"),
        "{}",
        unsupported(&report_of(&report))
    );
}

// ---------------------------------------------------------------------------
// A failing comparison exits `2` and its report names the difference.
//
// Each gate below runs against a perturbed copy of the committed golden: a
// temporary golden directory of symlinks to the committed entries, one
// altered copy, and a copied manifest whose digest of that file matches the
// copy.  The reference checkout is three placeholder scripts the manifest
// names, so no test here depends on `../SAG-Benchmark`.
// ---------------------------------------------------------------------------

/// The committed golden, read-only.
const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../golden");

/// A reference checkout of three placeholder scripts under `root`, with the
/// manifest's `reference` section naming their digest.
fn placeholder_reference(root: &Path) -> (std::path::PathBuf, Value) {
    let dir = root.join("reference");
    fs::create_dir_all(&dir).expect("reference dir");
    let source = b"reference placeholder";
    for name in ["sag2.py", "sag2_rank.py", "chunking.py"] {
        fs::write(dir.join(name), source).expect("reference file");
    }
    (dir, reference(&sha256_hex(source)))
}

/// The lines of a committed text golden.
fn committed_lines(name: &str) -> Vec<String> {
    fs::read_to_string(Path::new(GOLDEN).join(name))
        .expect(name)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// JSONL text: one record per line, the last line ended.
fn jsonl(lines: &[String]) -> String {
    format!("{}\n", lines.join("\n"))
}

/// No other JSONL line's `"case_id"` contains line `at`'s, so that
/// `--filter` on it selects that case alone.
fn is_sole_case(lines: &[String], at: usize) -> bool {
    fn case_id(line: &str) -> &str {
        let at = line.find("\"case_id\":").expect("a case id") + "\"case_id\":".len();
        let id = line[at..]
            .trim_start()
            .strip_prefix('"')
            .expect("a quoted id");
        &id[..id.find('"').expect("the end of the id")]
    }
    !lines
        .iter()
        .enumerate()
        .any(|(other, line)| other != at && case_id(line).contains(case_id(&lines[at])))
}

/// `text` with its first character replaced.
fn first_char_replaced(text: &str) -> String {
    assert!(text.is_char_boundary(1), "an ASCII first byte in {text:?}");
    let replacement = if text.starts_with('X') { "Y" } else { "X" };
    format!("{replacement}{}", &text[1..])
}

/// One hit more than the index returns: appended to `hits` and to the three
/// projections the golden keeps of its hit list, which must agree.
fn expect_one_hit_more(case: &mut Value) {
    const ABSENT: i64 = i64::MAX;
    for (list, value) in [
        ("ids", json!(ABSENT)),
        ("document_ids", json!(ABSENT)),
        ("scores_bits", json!("0000000000000000")),
    ] {
        case[list].as_array_mut().expect(list).push(value);
    }
    case["hits"].as_array_mut().expect("hits").push(json!({
        "id": ABSENT,
        "document_id": ABSENT,
        "title": "",
        "heading": "",
        "content": "",
        "spans": "[]",
        "characters": 0,
        "source_id": "",
        "score_bits": "0000000000000000",
    }));
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(data).expect("gzip");
    encoder.finish().expect("gzip")
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Read as _;
    let mut data = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut data)
        .expect("gunzip");
    data
}

/// A golden under `root`: every committed entry symlinked but `altered`,
/// which is written from `bytes`, and `manifest.json`, a copy of the
/// committed manifest whose digest (and line count) of `altered` agree with
/// the copy.  Returns the directory and the manifest.
fn perturbed_golden(root: &Path, altered: &str, bytes: &[u8]) -> (std::path::PathBuf, Value) {
    let golden = root.join("golden");
    fs::create_dir_all(&golden).expect("golden dir");
    for entry in fs::read_dir(GOLDEN).expect("committed golden") {
        let entry = entry.expect("golden entry");
        let name = entry.file_name();
        if name == altered || name == "manifest.json" {
            continue;
        }
        std::os::unix::fs::symlink(entry.path(), golden.join(name)).expect("symlink");
    }
    fs::write(golden.join(altered), bytes).expect("altered copy");
    let mut manifest: Value = serde_json::from_str(
        &fs::read_to_string(Path::new(GOLDEN).join("manifest.json")).expect("manifest.json"),
    )
    .expect("manifest json");
    let file = manifest["files"]
        .as_array_mut()
        .expect("files")
        .iter_mut()
        .find(|file| file["path"] == altered)
        .expect("the manifest lists the file");
    file["sha256"] = json!(sha256_hex(bytes));
    if file["lines"].is_u64() {
        // A gzip golden is counted after decompression.
        let data = if altered.ends_with(".gz") {
            gunzip(bytes)
        } else {
            bytes.to_vec()
        };
        file["lines"] = json!(data.iter().filter(|byte| **byte == b'\n').count());
    }
    (golden, manifest)
}

/// Write `manifest` with the placeholder reference into `golden` and run
/// `sag2-cli verify --gate <gate>` on it; the reference checkout and the
/// index cache stay under `root`.  Returns the output and the report.
fn run_gate(
    root: &Path,
    gate: &str,
    golden: &Path,
    mut manifest: Value,
    args: &[&str],
) -> (Output, Value) {
    let (reference, section) = placeholder_reference(root);
    manifest["reference"] = section;
    fs::write(golden.join("manifest.json"), manifest.to_string()).expect("manifest");
    let report = root.join("report.json");
    let output = Command::new(env!("CARGO_BIN_EXE_sag2-cli"))
        .args(["verify", "--gate", gate, "--golden"])
        .arg(golden)
        .arg("--reference")
        .arg(reference)
        .arg("--index-cache")
        .arg(root.join("cache"))
        .arg("--report")
        .arg(&report)
        .args(args)
        .output()
        .expect("run sag2-cli");
    (output, report_of(&report))
}

/// The gate ran to a failing comparison: exit code `2`.
fn assert_exit_two(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The report's one failure, in a report without ulp flips.
fn only_failure(report: &Value) -> &Value {
    let failures = report["failures"].as_array().expect("failures");
    assert_eq!(failures.len(), 1, "{failures:#?}");
    assert!(
        report["ulp_flips"]
            .as_array()
            .expect("ulp_flips")
            .is_empty(),
        "{report}"
    );
    &failures[0]
}

#[test]
fn gate_a_exits_two_naming_the_altered_id() {
    let started = Instant::now();
    let temp = tempfile::tempdir().expect("temp dir");
    // One case's first ranked id, moved by one wherever the golden records it.
    let mut lines = committed_lines("retrieve.jsonl");
    let at = (0..lines.len())
        .find(|&at| {
            is_sole_case(&lines, at)
                && serde_json::from_str::<Value>(&lines[at]).expect("a case")["ids"]
                    .as_array()
                    .is_some_and(|ids| !ids.is_empty())
        })
        .expect("a case of its own with a hit");
    let mut case: Value = serde_json::from_str(&lines[at]).expect("a case");
    let id = case["ids"][0].as_i64().expect("a ranked id");
    case["ids"][0] = json!(id + 1);
    case["hits"][0]["id"] = json!(id + 1);
    let case_id = case["case_id"].as_str().expect("a case id").to_owned();
    lines[at] = case.to_string();
    let (golden, manifest) =
        perturbed_golden(temp.path(), "retrieve.jsonl", jsonl(&lines).as_bytes());

    let (output, report) = run_gate(temp.path(), "A", &golden, manifest, &["--filter", &case_id]);

    assert_exit_two(&output);
    let gate = &report["gates"]["A"];
    assert_eq!(
        (
            gate["cases"].as_u64(),
            gate["passed"].as_u64(),
            gate["failed"].as_u64()
        ),
        (Some(1), Some(0), Some(1)),
        "{report}"
    );
    let failure = only_failure(&report);
    assert_eq!(failure["case_id"], json!(case_id), "{failure}");
    assert_eq!(failure["path"], json!("hits[0].id"), "{failure}");
    assert_eq!(
        failure["expected"],
        json!((id + 1).to_string()),
        "{failure}"
    );
    assert_eq!(failure["actual"], json!(id.to_string()), "{failure}");
    eprintln!(
        "gate_a_exits_two_naming_the_altered_id: {:.2} s",
        started.elapsed().as_secs_f32()
    );
}

/// `bits`, the golden's little-endian `struct.pack('<d')` hex, with the last
/// bit of its mantissa flipped: one unit in the last place.  In that text
/// the first byte is the mantissa's least significant one, so its last bit
/// is the low bit of the second digit.
fn last_bit_flipped(bits: &str) -> String {
    assert_eq!(bits.len(), 16, "little-endian `struct.pack('<d')` hex");
    let low = u32::from_str_radix(&bits[1..2], 16).expect("a hex digit") ^ 1;
    format!("{}{low:x}{}", &bits[..1], &bits[2..])
}

/// `bits`, the golden's little-endian hex, as the integer bit pattern a
/// report's `actual` column shows.
fn bit_pattern(bits: &str) -> String {
    let mut bytes = [0_u8; 8];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&bits[index * 2..index * 2 + 2], 16).expect("a hex byte");
    }
    format!("{:016x}", f64::from_le_bytes(bytes).to_bits())
}

#[test]
fn gate_a_classifies_a_last_bit_score_difference_as_an_ulp_flip() {
    let started = Instant::now();
    let temp = tempfile::tempdir().expect("temp dir");
    // One case's first score, one unit in the last place off wherever the
    // golden records it: both projections, which must agree.
    let mut lines = committed_lines("retrieve.jsonl");
    let at = (0..lines.len())
        .find(|&at| {
            let case: Value = serde_json::from_str(&lines[at]).expect("a case");
            is_sole_case(&lines, at)
                && case["hits"][0]["score_bits"]
                    .as_str()
                    .is_some_and(|bits| bits.len() == 16)
        })
        .expect("a case of its own with a scored hit");
    let mut case: Value = serde_json::from_str(&lines[at]).expect("a case");
    let committed = case["hits"][0]["score_bits"]
        .as_str()
        .expect("score bits")
        .to_owned();
    let flipped = last_bit_flipped(&committed);
    // The seed differs in one bit: one unit in the last place.
    assert_eq!(
        u64::from_str_radix(&bit_pattern(&committed), 16).expect("the bits")
            ^ u64::from_str_radix(&bit_pattern(&flipped), 16).expect("the bits"),
        1
    );
    case["hits"][0]["score_bits"] = json!(flipped);
    case["scores_bits"][0] = json!(flipped);
    let case_id = case["case_id"].as_str().expect("a case id").to_owned();
    lines[at] = case.to_string();
    let (golden, manifest) =
        perturbed_golden(temp.path(), "retrieve.jsonl", jsonl(&lines).as_bytes());

    let (output, report) = run_gate(temp.path(), "A", &golden, manifest, &["--filter", &case_id]);

    // An ulp flip is a bit difference first (`eq_f64` only classifies it):
    // the case fails, the gate exits 2, and the flip is counted apart.
    assert_exit_two(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line == "gate A: 1 cases, 0 passed, 1 failed, 1 ulp_flips"),
        "stdout: {stdout}"
    );
    let gate = &report["gates"]["A"];
    assert_eq!(
        (
            gate["cases"].as_u64(),
            gate["passed"].as_u64(),
            gate["failed"].as_u64(),
            gate["ulp_flips"].as_u64()
        ),
        (Some(1), Some(0), Some(1), Some(1)),
        "{report}"
    );
    let failures = report["failures"].as_array().expect("failures");
    assert_eq!(failures.len(), 1, "{report}");
    assert_eq!(failures[0]["path"], json!("hits[0].score"), "{failures:#?}");
    let flips = report["ulp_flips"].as_array().expect("ulp_flips");
    assert_eq!(flips.len(), 1, "{report}");
    assert_eq!(flips[0]["case_id"], json!(case_id), "{flips:#?}");
    assert_eq!(flips[0]["position"], json!(0), "{flips:#?}");
    assert_eq!(flips[0]["expected"], json!(flipped), "{flips:#?}");
    assert_eq!(
        flips[0]["actual"],
        json!(bit_pattern(&committed)),
        "{flips:#?}"
    );
    eprintln!(
        "gate_a_classifies_a_last_bit_score_difference_as_an_ulp_flip: {:.2} s",
        started.elapsed().as_secs_f32()
    );
}

#[test]
fn gate_b_exits_two_naming_the_altered_sort_key_weight() {
    let started = Instant::now();
    let temp = tempfile::tempdir().expect("temp dir");
    // One term's second sort-key weight, moved by one.
    let mut lines = committed_lines("sk_vocab.jsonl");
    let at = (0..lines.len())
        .find(|&at| {
            serde_json::from_str::<Value>(&lines[at]).expect("a term")["key"]
                .as_array()
                .is_some_and(|key| key.len() >= 2)
        })
        .expect("a term with two weights");
    let mut line: Value = serde_json::from_str(&lines[at]).expect("a term");
    let golden_key: Vec<u32> = serde_json::from_value(line["key"].clone()).expect("weights");
    let mut changed = golden_key.clone();
    changed[1] += 1;
    let case_id = format!("sortkey/vocab/{}", line["term"].as_str().expect("a term"));
    line["key"] = json!(changed);
    lines[at] = line.to_string();
    let (golden, manifest) =
        perturbed_golden(temp.path(), "sk_vocab.jsonl", jsonl(&lines).as_bytes());

    let (output, report) = run_gate(
        temp.path(),
        "B",
        &golden,
        manifest,
        &["--fixtures", "sortkeys"],
    );

    assert_exit_two(&output);
    let section = &report["gates"]["B"]["sections"]["sortkeys"];
    assert_eq!(section["vocab_key_diffs"], json!(1), "{report}");
    assert_eq!(section["passed"], json!(false), "{report}");
    let failure = only_failure(&report);
    assert_eq!(failure["case_id"], json!(case_id), "{failure}");
    assert_eq!(failure["path"], json!("key"), "{failure}");
    assert_eq!(
        failure["expected"],
        json!(format!("{changed:?}")),
        "{failure}"
    );
    assert_eq!(
        failure["actual"],
        json!(format!("{golden_key:?}")),
        "{failure}"
    );
    eprintln!(
        "gate_b_exits_two_naming_the_altered_sort_key_weight: {:.2} s",
        started.elapsed().as_secs_f32()
    );
}

#[test]
fn gate_c_exits_two_naming_the_altered_field() {
    let started = Instant::now();
    let temp = tempfile::tempdir().expect("temp dir");
    let compressed = fs::read(Path::new(GOLDEN).join("search.jsonl.gz")).expect("golden");
    let mut lines: Vec<String> = String::from_utf8(gunzip(&compressed))
        .expect("UTF-8")
        .lines()
        .map(str::to_owned)
        .collect();
    // One case's first ranked id, moved by one.
    let at = (0..lines.len())
        .find(|&at| is_sole_case(&lines, at))
        .expect("a case of its own");
    let mut case: Value = serde_json::from_str(&lines[at]).expect("a case");
    let id = case["ranked_ids"][0].as_i64().expect("a ranked id");
    case["ranked_ids"][0] = json!(id + 1);
    let case_id = case["case_id"].as_str().expect("a case id").to_owned();
    lines[at] = case.to_string();
    let (golden, manifest) = perturbed_golden(
        temp.path(),
        "search.jsonl.gz",
        &gzip(jsonl(&lines).as_bytes()),
    );

    let (output, report) = run_gate(
        temp.path(),
        "C",
        &golden,
        manifest,
        &["--fixtures", "search", "--filter", &case_id],
    );

    assert_exit_two(&output);
    let gate = &report["gates"]["C"];
    assert_eq!(
        (
            gate["cases"].as_u64(),
            gate["passed"].as_u64(),
            gate["failed"].as_u64()
        ),
        (Some(1), Some(0), Some(1)),
        "{report}"
    );
    let subchecks = &gate["subchecks"];
    assert_eq!(
        (
            subchecks["c1_payloads"]["passed"].as_u64(),
            subchecks["c2_result"]["passed"].as_u64()
        ),
        (Some(1), Some(0)),
        "{report}"
    );
    let failure = only_failure(&report);
    assert_eq!(failure["case_id"], json!(case_id), "{failure}");
    assert_eq!(failure["path"], json!("result.ranked_ids[0]"), "{failure}");
    assert_eq!(
        failure["expected"],
        json!((id + 1).to_string()),
        "{failure}"
    );
    assert_eq!(failure["actual"], json!(id.to_string()), "{failure}");
    eprintln!(
        "gate_c_exits_two_naming_the_altered_field: {:.2} s",
        started.elapsed().as_secs_f32()
    );
}

#[test]
fn gate_d_exits_two_naming_the_altered_token() {
    let started = Instant::now();
    let temp = tempfile::tempdir().expect("temp dir");
    // One segment's first token, changed.  The altered copy holds that segment
    // alone, the smallest case the fixture can select: the manifest's digest,
    // line count and segment count follow the copy, so the gate compares one
    // segment where the committed fixture holds 8,830.
    let lines = committed_lines("tokenizer.jsonl");
    let mut segment: Value = serde_json::from_str(&lines[0]).expect("a segment");
    let tokens: Vec<String> = serde_json::from_value(segment["tokens"].clone()).expect("tokens");
    let case_id = segment["segment_id"]
        .as_str()
        .expect("a segment id")
        .to_owned();
    let mut changed = tokens.clone();
    changed[0] = first_char_replaced(&tokens[0]);
    segment["tokens"] = json!(changed);
    let (golden, mut manifest) = perturbed_golden(
        temp.path(),
        "tokenizer.jsonl",
        jsonl(&[segment.to_string()]).as_bytes(),
    );
    manifest["tokenizer"]["segments"] = json!(1);

    let (output, report) = run_gate(
        temp.path(),
        "D",
        &golden,
        manifest,
        &["--fixtures", "tokenizer"],
    );

    assert_exit_two(&output);
    let section = &report["gates"]["D"]["sections"]["tokenizer"];
    let segments = section["segments_total"].as_u64().expect("segments_total");
    assert_eq!(section["segments_equal"], json!(segments - 1), "{report}");
    assert_eq!(section["token_positions_diff"], json!(1), "{report}");
    let failure = only_failure(&report);
    assert_eq!(failure["case_id"], json!(case_id), "{failure}");
    assert_eq!(failure["path"], json!("tokens[0]"), "{failure}");
    assert_eq!(
        failure["expected"],
        json!(format!("{:?}", changed[0])),
        "{failure}"
    );
    assert_eq!(
        failure["actual"],
        json!(format!("{:?}", tokens[0])),
        "{failure}"
    );
    eprintln!(
        "gate_d_exits_two_naming_the_altered_token: {:.2} s",
        started.elapsed().as_secs_f32()
    );
}

#[test]
fn gate_a_beyond_the_failure_cap_counts_every_case_failed() {
    let started = Instant::now();
    let temp = tempfile::tempdir().expect("temp dir");
    // Every case fails on one value.  A case that expects hits gets one hit
    // more than the index returns; the case that expects an error passes
    // whenever retrieval fails, whatever its hits, so it loses that
    // expectation instead.
    let mut lines = committed_lines("retrieve.jsonl");
    for line in &mut lines {
        let mut case: Value = serde_json::from_str(line).expect("a case");
        if case["error"].is_string() {
            case.as_object_mut().expect("a case").remove("error");
        } else {
            expect_one_hit_more(&mut case);
        }
        *line = case.to_string();
    }
    let cases = lines.len();
    let (golden, manifest) =
        perturbed_golden(temp.path(), "retrieve.jsonl", jsonl(&lines).as_bytes());

    let (output, report) = run_gate(temp.path(), "A", &golden, manifest, &[]);

    assert_exit_two(&output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("gate A: {cases} cases, 0 passed, {cases} failed,")),
        "{stdout}"
    );
    let gate = &report["gates"]["A"];
    assert_eq!(
        (
            gate["cases"].as_u64(),
            gate["passed"].as_u64(),
            gate["failed"].as_u64()
        ),
        (Some(cases as u64), Some(0), Some(cases as u64)),
        "{report}"
    );
    // The report's failure store is capped at 200 entries.
    let failures = report["failures"].as_array().expect("failures");
    assert!(failures.len() <= 200, "{} failures stored", failures.len());
    eprintln!(
        "gate_a_beyond_the_failure_cap_counts_every_case_failed: {:.2} s",
        started.elapsed().as_secs_f32()
    );
}
