//! The scaffolding of the seeded-divergence tests (audit finding 008) that the gates' test modules
//! share: the committed golden, a perturbed copy of it, and the report entries a comparator must
//! record.

use std::fs;
use std::path::{Path, PathBuf};

use sag2_index::{open_readonly, CorpusIndex, Hit, Profile, QueryOptions};

use super::gate_d::{read_chunk_goldens, IndexGolden};
use super::manifest::{Case, HitGolden, Manifest};
use super::report::Failure;
use super::values::{bits_to_f64, gunzip, hex_bits, sha256_hex};
use super::Options;

pub(super) fn hit() -> Hit {
    Hit {
        id: 1,
        document_id: 1,
        title: "Anchor".to_owned(),
        heading: "".to_owned(),
        content: "body".to_owned(),
        full_doc: Some("body".to_owned()),
        spans: vec![(0, 4)],
        characters: 4,
        source_id: "0".to_owned(),
        score: -1.5,
    }
}

pub(super) fn case(hits: Vec<HitGolden>) -> Case {
    Case {
        case_id: "C0/test".to_owned(),
        fixture: "C0".to_owned(),
        expression: "\"anchor\"".to_owned(),
        excluded: Vec::new(),
        limit: 7,
        term: None,
        ids: hits.iter().map(|hit| hit.id).collect(),
        document_ids: hits.iter().map(|hit| hit.document_id).collect(),
        scores_bits: hits.iter().map(|hit| hit.score_bits.clone()).collect(),
        hits,
        error: None,
    }
}

/// The committed golden, read-only.
const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../golden");

pub(super) fn golden_path(name: &str) -> PathBuf {
    Path::new(GOLDEN).join(name)
}

/// `Options` over the committed golden, its `cache` and `report` under
/// the caller's temporary `root`.  Nothing writes through it: the two
/// functions that copy an index into `cache` never receive it.
pub(super) fn committed_options(root: &Path) -> Options {
    options_on(PathBuf::from(GOLDEN), root)
}

/// The committed `manifest.json`, as the gate reads it.
pub(super) fn committed_manifest() -> Manifest {
    let text = fs::read_to_string(golden_path("manifest.json")).expect("manifest.json");
    serde_json::from_str(&text).expect("manifest.json parses")
}

/// The committed `manifest.json`, as JSON.
pub(super) fn committed_manifest_value() -> serde_json::Value {
    let text = fs::read_to_string(golden_path("manifest.json")).expect("manifest.json");
    serde_json::from_str(&text).expect("manifest.json parses")
}

/// A golden directory under `root` holding `files` and a copy of the
/// committed `manifest.json` whose digest (and line count) of each agree
/// with what was written; `adjust` edits the manifest before it is
/// written.  Returns the directory and the manifest as the gates read it.
pub(super) fn golden_with(
    root: &Path,
    files: &[(&str, &[u8])],
    adjust: impl FnOnce(&mut serde_json::Value),
) -> (PathBuf, Manifest) {
    let golden = root.join("golden");
    fs::create_dir_all(&golden).expect("golden directory");
    let mut manifest = committed_manifest_value();
    for (name, bytes) in files {
        fs::write(golden.join(name), bytes).expect("write a golden file");
        let entry = manifest["files"]
            .as_array_mut()
            .expect("manifest files")
            .iter_mut()
            .find(|file| file["path"] == *name)
            .unwrap_or_else(|| panic!("manifest lists {name}"));
        entry["sha256"] = serde_json::json!(sha256_hex(bytes));
        if entry["lines"].as_u64().is_some() {
            // A gzip-compressed JSONL golden is counted after decompression.
            let data = if name.ends_with(".gz") {
                gunzip(Path::new(name), bytes).expect("decompress")
            } else {
                bytes.to_vec()
            };
            let lines = data.iter().filter(|byte| **byte == b'\n').count();
            entry["lines"] = serde_json::json!(lines);
        }
    }
    adjust(&mut manifest);
    fs::write(golden.join("manifest.json"), manifest.to_string()).expect("write manifest");
    let parsed = serde_json::from_value(manifest).expect("the adjusted manifest parses");
    (golden, parsed)
}

/// `Options` reading `golden`; the index cache and the report stay under
/// `root`, never in the shared default locations.
pub(super) fn options_on(golden: PathBuf, root: &Path) -> Options {
    Options {
        golden,
        cache: root.join("cache"),
        report: root.join("report.json"),
        ..Options::default()
    }
}

/// The committed reference index of `fixture`, copied into a temporary
/// directory and opened as the gates open one.
pub(super) fn opened(fixture: &str) -> (tempfile::TempDir, CorpusIndex) {
    let manifest = committed_manifest();
    let entry = manifest
        .fixtures
        .iter()
        .find(|entry| entry.fixture == fixture)
        .unwrap_or_else(|| panic!("manifest fixture {fixture}"));
    let directory = tempfile::tempdir().expect("index directory");
    let path = directory.path().join(&entry.index);
    fs::copy(golden_path("indexes").join(&entry.index), &path).expect("copy the index");
    let index = open_readonly(
        &path,
        &entry.signature,
        Profile::Sag2ZhV1,
        QueryOptions::default(),
    )
    .map_err(|error| format!("{error}"))
    .expect("open the reference index");
    (directory, index)
}

/// A report entry a comparator must record: `case_id` and `path` equal,
/// `expected` and `actual` showing the two values.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Recorded {
    case_id: String,
    path: String,
    expected: String,
    actual: String,
}

pub(super) fn recorded(
    case_id: impl Into<String>,
    path: impl Into<String>,
    expected: impl Into<String>,
    actual: impl Into<String>,
) -> Recorded {
    Recorded {
        case_id: case_id.into(),
        path: path.into(),
        expected: expected.into(),
        actual: actual.into(),
    }
}

fn assert_entries(entries: &[Recorded], wanted: &[Recorded], case: &str) {
    assert_eq!(entries.len(), wanted.len(), "{case}: recorded {entries:#?}");
    for (entry, wanted) in entries.iter().zip(wanted) {
        assert_eq!(entry.case_id, wanted.case_id, "{case}: case of {entry:#?}");
        assert_eq!(entry.path, wanted.path, "{case}: path of {entry:#?}");
        assert!(
            entry.expected.contains(&wanted.expected),
            "{case}: expected of {entry:#?} does not show {:?}",
            wanted.expected
        );
        assert!(
            entry.actual.contains(&wanted.actual),
            "{case}: actual of {entry:#?} does not show {:?}",
            wanted.actual
        );
    }
}

/// `failures` is exactly `wanted`.
pub(super) fn assert_failures(failures: &[Failure], wanted: &[Recorded], case: &str) {
    let shown: Vec<Recorded> = failures
        .iter()
        .map(|failure| Recorded {
            case_id: failure.case_id.clone(),
            path: failure.path.clone(),
            expected: failure.expected.clone(),
            actual: failure.actual.clone(),
        })
        .collect();
    assert_entries(&shown, wanted, case);
}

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

pub(super) fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(data).expect("gzip");
    encoder.finish().expect("gzip")
}

/// The value at a record path such as `queries[0].selected[1].bm25_rank`.
pub(super) fn at<'value>(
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

/// `text` with its first character replaced, for a byte-for-byte comparison.
pub(super) fn first_char_replaced(text: &str) -> String {
    let replacement = if text.starts_with('X') { "Y" } else { "X" };
    let mut rest = text.chars();
    rest.next();
    format!("{replacement}{}", rest.as_str())
}

/// How a test changes one field of a golden record.
#[derive(Clone, Copy)]
pub(super) enum Change {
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
pub(super) fn altered(record: &mut serde_json::Value, path: &str, change: Change) -> Recorded {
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

/// What a seeded divergence must produce.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Seeded {
    pub(super) failures: Vec<Recorded>,
    pub(super) ulp_flips: Vec<Recorded>,
}

impl From<Recorded> for Seeded {
    fn from(failure: Recorded) -> Self {
        Seeded {
            failures: vec![failure],
            ulp_flips: Vec::new(),
        }
    }
}

impl From<Vec<Recorded>> for Seeded {
    fn from(failures: Vec<Recorded>) -> Self {
        Seeded {
            failures,
            ulp_flips: Vec::new(),
        }
    }
}

/// One seeded divergence of a golden record (`Seed` is `sag2_index`'s).
pub(super) type Divergence = fn(&mut serde_json::Value) -> Seeded;

/// The unperturbed record records nothing; every seeded divergence
/// records exactly what its seed says.
pub(super) fn assert_seeded(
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

/// The fixture `compare_index` needs at its smallest in each layout,
/// built as the gate builds it: `C5`, the smallest `index_expected.jsonl`
/// fixture with the materialised schema (16 `chunks` rows carrying
/// `content` and `full_doc`) and with D4 probes (12); `C6-source`, the
/// only contentless one (8 rows, 3 `source_files` rows).  Returns the
/// directory, the index, the resolved source tree of a contentless
/// fixture and the record's JSON line, to deserialize a fresh copy for
/// every seeded divergence.
pub(super) fn built(fixture: &str) -> (tempfile::TempDir, PathBuf, Option<PathBuf>, String) {
    let directory = tempfile::tempdir().expect("index build directory");
    let options = committed_options(directory.path());
    let (line, golden): (String, IndexGolden) =
        fs::read_to_string(golden_path("index_expected.jsonl"))
            .expect("index_expected.jsonl")
            .lines()
            .filter_map(|line| {
                serde_json::from_str::<IndexGolden>(line)
                    .ok()
                    .map(|golden| (line.to_owned(), golden))
            })
            .find(|(_, golden)| golden.fixture == fixture)
            .unwrap_or_else(|| panic!("{fixture} in index_expected.jsonl"));
    let chunks = read_chunk_goldens(&options).expect("chunks.jsonl");
    let documents: Vec<sag2_index::Document> = chunks
        .iter()
        .filter(|entry| entry.fixture == golden.fixture)
        .map(|entry| sag2_index::Document {
            title: &entry.title,
            text: &entry.source,
            path: entry.path.as_deref(),
            idx: match entry.idx.as_deref() {
                Some(text) => sag2_index::DocumentIdx::Text(text),
                None => sag2_index::DocumentIdx::Absent,
            },
        })
        .collect();
    let source_dir = golden.source_dir.as_deref().map(|relative| {
        fs::canonicalize(golden_path(relative))
            .unwrap_or_else(|error| panic!("resolve {relative}: {error}"))
    });
    let path = directory.path().join(&golden.index);
    sag2_index::CorpusIndex::open(
        &path,
        &documents,
        &golden.fingerprint,
        sag2_index::IndexOptions {
            chunk_chars: golden.chunk_chars,
            index_workers: 1,
            source_dir: source_dir.clone(),
            profile: Profile::Sag2ZhV1,
            dictionary_dir: None,
            rebuild: sag2_index::RebuildPolicy::Always,
            force: false,
        },
    )
    .map_err(|error| format!("{error}"))
    .unwrap_or_else(|error| panic!("build {fixture}: {error}"));
    (directory, path, source_dir, line)
}

/// One of the committed binary goldens, decompressed.
pub(super) fn decompressed(name: &str) -> Vec<u8> {
    let path = golden_path(name);
    gunzip(&path, &fs::read(&path).expect(name)).expect("decompress")
}
