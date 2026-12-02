//! `sag2-cli verify --gate A|B|C|D`: replay the golden gate cases (design §1.1,
//! §1.3, §4.4, §5.5, §7.2-§7.3).
//!
//! Gate A replays the retrieved hits; Gate B compares pyuca's sort keys over
//! the vocabulary, every code point and 200,000 comparison pairs; Gate C
//! (`--fixtures search,journal`) compares every search case's request payload
//! bytes and result, under the oracle judge and again replayed from the
//! committed journal; Gate D compares the tokenizer against the frozen
//! reference lines, every corpus segment, the ASCII cross product and the
//! exhaustive per-code-point Unicode tables.
//!
//! Gate D `index` implements design §1.4's sub-checks: D1 (`sqlite_master`
//! name/type/sql, whitespace-normalised), D2 (signature and statistics), D3
//! (every `chunks` row and every `chunk_fts` row) and D4 (24 `(rowid, bm25)`
//! probes replayed with the reference ranking SQL).
//!
//! Comparison uses only the §1.0 tolerance functions: the ordered hit rows are
//! compared field by field (`eq_ids` on `id`/`document_id`, `eq_str` on the
//! §1.1 materialisation fields, `eq_f64_bits` on the scores and on
//! `diversity_idf`).  Exit codes follow §1.0: `0` passed, `2` a comparison
//! failed, `3` the tooling/data cannot be used.  A gate run outside the
//! certified toolchain, or against a reference checkout that is not the one
//! the goldens came from, compares nothing and exits `3` (design §1.0 rule 2,
//! §7.1).

mod gate_a;
mod gate_b;
mod gate_c;
mod gate_d;
mod manifest;
mod preflight;
mod report;
#[cfg(test)]
mod support;
mod values;

use std::path::PathBuf;
use std::process::ExitCode;

use gate_a::run_gate_a;
use gate_b::run_gate_b;
use gate_c::run_gate_c;
use gate_d::run_gate_d;
use preflight::DEFAULT_REFERENCE;
use report::write_report;

struct Options {
    gate: String,
    golden: PathBuf,
    cache: PathBuf,
    report: PathBuf,
    filter: Option<String>,
    reference: PathBuf,
    fixtures: Option<Vec<String>>,
    /// Keep the indexes `--gate D --fixtures index` builds here.
    index_dir: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            gate: "A".to_owned(),
            golden: PathBuf::from("golden"),
            cache: std::env::temp_dir().join("sag2-verify-cache"),
            report: PathBuf::from("report.json"),
            filter: None,
            reference: PathBuf::from(DEFAULT_REFERENCE),
            fixtures: None,
            index_dir: None,
        }
    }
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Options::default();
        let mut index = 0;
        while index < args.len() {
            let flag = args[index].as_str();
            let value = args
                .get(index + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))?;
            match flag {
                "--gate" => options.gate = value,
                "--golden" => options.golden = PathBuf::from(value),
                "--index-cache" => options.cache = PathBuf::from(value),
                "--report" => options.report = PathBuf::from(value),
                "--filter" => options.filter = Some(value),
                "--reference" => options.reference = PathBuf::from(value),
                "--index-dir" => options.index_dir = Some(PathBuf::from(value)),
                "--fixtures" => {
                    options.fixtures = Some(
                        value
                            .split(',')
                            .map(|fixture| fixture.trim().to_owned())
                            .filter(|fixture| !fixture.is_empty())
                            .collect(),
                    )
                }
                other => return Err(format!("unknown argument {other}")),
            }
            index += 2;
        }
        Ok(options)
    }
}

pub fn verify(args: &[String]) -> ExitCode {
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("verify: {message}");
            eprintln!("{}", usage());
            return ExitCode::from(3);
        }
    };
    match run(&options) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("verify: {message}");
            let report = serde_json::json!({
                "golden": {"dir": options.golden.display().to_string()},
                "tolerances": {"level": "S", "f64": "bits", "ids": "exact"},
                "gates": {},
                "failures": [],
                "ulp_flips": [],
                "unsupported": [message],
                "excluded_fields": [],
                "excluded_checks": ["db_physical_bytes"],
            });
            write_report(&options.report, &report);
            ExitCode::from(3)
        }
    }
}

pub fn usage() -> &'static str {
    "usage: sag2-cli verify --gate A|B|C|D --golden golden/ \
     [--fixtures tokenizer,chunks,index,freq|sortkeys|expansion|search,journal] [--reference <scripts>] \
     [--index-cache <dir>] [--index-dir <dir>] [--filter <substring>] \
     [--report report.json]"
}

fn run(options: &Options) -> Result<ExitCode, String> {
    match options.gate.to_ascii_uppercase().as_str() {
        "A" => run_gate_a(options),
        "B" => run_gate_b(options),
        "C" => run_gate_c(options),
        "D" => run_gate_d(options),
        other => Err(format!(
            "gate {other} is not implemented; gates A, B, C and D have goldens"
        )),
    }
}
