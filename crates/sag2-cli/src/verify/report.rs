//! The gate report: the failure record, the buffer cap and the report file.

use std::fs;
use std::path::Path;

use serde::Serialize;

/// Failures are buffered so the report shows the full picture (§1.0 rule 1).
pub(super) const MAX_FAILURES: usize = 200;

#[derive(Serialize)]
pub(super) struct Failure {
    pub(super) case_id: String,
    pub(super) path: String,
    pub(super) expected: String,
    pub(super) actual: String,
    pub(super) delta: Option<f64>,
}

/// A failure buffer that always counts, even after the report buffer is full.
pub(super) struct GateFailures<'a> {
    failures: &'a mut Vec<Failure>,
    pub(super) diffs: usize,
}

impl<'a> GateFailures<'a> {
    pub(super) fn new(failures: &'a mut Vec<Failure>) -> Self {
        GateFailures { failures, diffs: 0 }
    }

    pub(super) fn push(
        &mut self,
        case_id: &str,
        path: impl Into<String>,
        expected: impl Into<String>,
        actual: impl Into<String>,
    ) {
        self.diffs += 1;
        if self.failures.len() < MAX_FAILURES {
            self.failures.push(Failure {
                case_id: case_id.to_owned(),
                path: path.into(),
                expected: expected.into(),
                actual: actual.into(),
                delta: None,
            });
        }
    }
}

pub(super) fn push_gate_failure(
    failures: &mut Vec<Failure>,
    case_id: &str,
    path: impl Into<String>,
    expected: impl Into<String>,
    actual: impl Into<String>,
) {
    if failures.len() < MAX_FAILURES {
        failures.push(Failure {
            case_id: case_id.to_owned(),
            path: path.into(),
            expected: expected.into(),
            actual: actual.into(),
            delta: None,
        });
    }
}

/// `failures` and `ulp_flips` both make the gate fail (design §1.1).
pub(super) fn failures_empty(report: &serde_json::Value) -> bool {
    report["failures"].as_array().is_some_and(Vec::is_empty)
        && report["ulp_flips"].as_array().is_some_and(Vec::is_empty)
}

pub(super) fn write_report(path: &Path, report: &serde_json::Value) {
    let rendered = match serde_json::to_string_pretty(report) {
        Ok(rendered) => rendered,
        Err(error) => {
            eprintln!("verify: cannot serialise the report: {error}");
            return;
        }
    };
    if let Err(error) = fs::write(path, rendered + "\n") {
        eprintln!("verify: cannot write {}: {error}", path.display());
    }
}
