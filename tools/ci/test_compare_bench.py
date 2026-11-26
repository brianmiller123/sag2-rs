#!/usr/bin/env python3
"""Tests for `tools/ci/compare_bench.py`, the `bench-determinism` gate.

Run with `python3 tools/ci/test_compare_bench.py`.

The tests drive the real comparator against the real committed golden and a
capture built from it: equal on every row the golden gates, plus the lines a
run adds that the golden leaves out.  No binary is needed.  A test fails if the
gate stops rejecting a broken golden or capture, stops requiring the run's
verdict, or stops naming what it rejected.

Coverage:

* the pass, with the counts the `GOLDEN: OK` line reports;
* the capture check (missing file, empty file) and the verdict check;
* a broken golden: a space-separated row, a duplicate key, two column headers;
* a broken capture: a duplicate header line, a duplicate metric row, a
  space-separated row, a second table, a missing golden header line, a missing
  metric, a drifted value, a value printed differently, an unknown metric;
* the guidance block that follows every comparison failure.
"""

from __future__ import annotations

import io
import sys
import tempfile
import unittest
from collections.abc import Sequence
from contextlib import redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import compare_bench  # noqa: E402  - local module after the path insert

GOLDEN = HERE.parent.parent / "crates" / "sag2-bench" / "golden" / "synthetic-2000.tsv"
GOLDEN_LINES = GOLDEN.read_text(encoding="utf-8").splitlines()
GOLDEN_HEADERS = [line for line in GOLDEN_LINES if line.startswith("#")]
COLUMN_HEADER = "metric\trepeat\tvalue"
GOLDEN_ROWS = [
    line for line in GOLDEN_LINES if line and not line.startswith("#") and line != COLUMN_HEADER
]

# Rows a run prints that the golden leaves out: the wall_ms samples and summary
# cells other than summary_n, and the memory counters.
RUN_ONLY_ROWS = [
    "wall_ms\twarmup\t496.340",
    "wall_ms\tr1\t366.803",
    "wall_ms\tr2\t358.954",
    "wall_ms\tsummary_min\t358.954",
    "wall_ms\tsummary_median\t362.879",
    "wall_ms\tsummary_max\t366.803",
    "wall_ms\tsummary_mean\t362.879",
    "rss_peak_kib\twarmup\t85720",
    "rss_peak_kib\tr1\t86272",
    "rss_peak_kib\tr2\t87128",
    "rss_hwm_growth_kib\twarmup\t76288",
    "rss_hwm_growth_kib\tr1\t552",
    "rss_hwm_growth_kib\tr2\t856",
]

# The harness's own verdict line: the pass mark, then what it compared.
PASSED_LOG = [
    "DETERMINISM: OK (samples compared: 2; documents=2000 chunks=2000 freq_keys=2011"
    " index_bytes=20938752)"
]

GUIDANCE = """\
A deliberate index-format change owns the golden change in the SAME commit:
refresh it with the exact command in crates/sag2-bench/README.md, section
"CI determinism gate". Never copy machine-dependent lines into the golden:
wall_ms samples, wall_ms summary_{min,median,max,mean}, rss_*, or
# index_workers (it follows the runner core count).
If this is the first run on a new platform, that run calibrates index_bytes
for the platform rather than proving drift: record the value, name the
platform in the README, and refresh the golden in that same commit.
Never weaken the gate to make it green.
"""


def key_of(row: str) -> str:
    """A row's `metric<TAB>repeat`: the name the gate reports a metric by."""
    return row.rpartition("\t")[0]


def value_of(row: str) -> str:
    return row.rpartition("\t")[2]


def passing_capture() -> list[str]:
    """A capture equal on every gated row, with the lines a run adds."""
    return GOLDEN_HEADERS + ["# index_workers: 16", COLUMN_HEADER] + GOLDEN_ROWS + RUN_ONLY_ROWS


def replaced(lines: Sequence[str], old: str, new: str) -> list[str]:
    return [new if line == old else line for line in lines]


class GateTest(unittest.TestCase):
    def setUp(self) -> None:
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        root = Path(work.name)
        self.golden = root / "golden.tsv"
        self.actual = root / "build.tsv"
        self.log = root / "build.err"
        self.write(self.golden, GOLDEN_LINES)
        self.write(self.actual, passing_capture())
        self.write(self.log, PASSED_LOG)

    @staticmethod
    def write(path: Path, lines: Sequence[str]) -> None:
        path.write_text("".join(f"{line}\n" for line in lines), encoding="utf-8")

    def run_gate(self) -> tuple[int, str]:
        """The gate's exit status and everything it printed."""
        arguments = [
            "--golden",
            str(self.golden),
            "--actual",
            str(self.actual),
            "--log",
            str(self.log),
        ]
        output = io.StringIO()
        with redirect_stdout(output):
            code = compare_bench.main(arguments)
        return code, output.getvalue()

    def assert_rejected(self, first_line: str) -> None:
        """Exit status 1, and `first_line` is the first line printed."""
        code, output = self.run_gate()
        self.assertEqual((code, output.splitlines()[:1]), (1, [first_line]))

    def test_capture_equal_on_gated_rows_passes(self) -> None:
        code, output = self.run_gate()
        self.assertEqual(code, 0)
        self.assertEqual(
            output,
            f"GOLDEN: OK ({len(GOLDEN_ROWS)} metrics, {len(GOLDEN_HEADERS) + 1} header lines,"
            " 1 table)\n",
        )

    def test_missing_capture_fails_before_any_comparison(self) -> None:
        self.actual.unlink()
        self.assert_no_tsv_captured()

    def test_empty_capture_fails_before_any_comparison(self) -> None:
        self.write(self.actual, [])
        self.assert_no_tsv_captured()

    def assert_no_tsv_captured(self) -> None:
        code, output = self.run_gate()
        self.assertEqual(
            (code, output),
            (
                1,
                f"GOLDEN: FAIL - no TSV captured at {self.actual}\n"
                "The run must print exactly one table to stdout; the reference is\n"
                f"{self.golden} (see crates/sag2-bench/README.md, 'CI determinism gate').\n",
            ),
        )

    def test_log_without_the_pass_mark_fails(self) -> None:
        self.write(
            self.log,
            ["DETERMINISM: MISMATCH", "  warmup vs r1: index_bytes 20938752 != 20938800"],
        )
        code, output = self.run_gate()
        self.assertEqual(
            (code, output),
            (
                1,
                "MISSING: DETERMINISM: OK (verdict in build.err)\n"
                f"GOLDEN: FAIL - compared against {self.golden}\n",
            ),
        )

    def test_space_separated_golden_row_is_malformed(self) -> None:
        space_row = GOLDEN_ROWS[0].replace("\t", " ")
        self.write(self.golden, replaced(GOLDEN_LINES, GOLDEN_ROWS[0], space_row))
        self.assert_rejected(
            "GOLDEN malformed line (tab-separated metric<TAB>repeat<TAB>value required):"
            f" {space_row}"
        )

    def test_duplicate_golden_key_is_rejected(self) -> None:
        self.write(self.golden, GOLDEN_LINES + [GOLDEN_ROWS[0]])
        self.assert_rejected(f"GOLDEN duplicate metric row: {key_of(GOLDEN_ROWS[0])}")

    def test_golden_with_two_column_headers_is_rejected(self) -> None:
        self.write(self.golden, GOLDEN_LINES + [COLUMN_HEADER])
        self.assert_rejected("GOLDEN: 2 column headers (expected exactly 1)")

    def test_duplicate_header_line_in_capture_is_rejected(self) -> None:
        repeated = GOLDEN_HEADERS[-1]
        self.write(self.actual, passing_capture() + [repeated])
        self.assert_rejected(f"DUPLICATE header line: {repeated}")

    def test_duplicate_metric_row_in_capture_is_rejected(self) -> None:
        self.write(self.actual, passing_capture() + [GOLDEN_ROWS[0]])
        self.assert_rejected(f"DUPLICATE metric row: {key_of(GOLDEN_ROWS[0])}")

    def test_space_separated_row_in_capture_is_rejected(self) -> None:
        space_row = GOLDEN_ROWS[0].replace("\t", " ")
        self.write(self.actual, passing_capture() + [space_row])
        self.assert_rejected(
            "UNEXPECTED line (not a # header or a tab-separated metric<TAB>repeat<TAB>value"
            f" row; the tool emits tabs, not spaces): {space_row}"
        )

    def test_second_table_in_capture_is_rejected(self) -> None:
        self.write(self.actual, passing_capture() + [COLUMN_HEADER])
        self.assert_rejected(
            "TABLE COUNT: 2 column headers (expected exactly 1; a second table is rejected)"
        )

    def test_missing_golden_header_line_is_rejected(self) -> None:
        missing = GOLDEN_HEADERS[0]
        self.write(self.actual, [line for line in passing_capture() if line != missing])
        self.assert_rejected(f"MISSING header line: {missing}")

    def test_missing_metric_is_rejected(self) -> None:
        row = GOLDEN_ROWS[0]
        self.write(self.actual, [line for line in passing_capture() if line != row])
        self.assert_rejected(f"MISSING metric: {key_of(row)}")

    def test_drifted_value_is_rejected_with_the_guidance(self) -> None:
        row = GOLDEN_ROWS[0]
        drifted = f"{key_of(row)}\t{int(value_of(row)) + 1}"
        self.write(self.actual, replaced(passing_capture(), row, drifted))
        code, output = self.run_gate()
        self.assertEqual(
            (code, output),
            (
                1,
                f"DRIFT {key_of(row)}: golden {value_of(row)}, run {value_of(drifted)}\n"
                f"GOLDEN: FAIL - {self.actual} does not match {self.golden}\n" + GUIDANCE,
            ),
        )

    def test_value_printed_differently_is_drift(self) -> None:
        # `2000.0` is the number `2000` printed another way, and another line.
        row = GOLDEN_ROWS[0]
        reprinted = f"{row}.0"
        self.write(self.actual, replaced(passing_capture(), row, reprinted))
        self.assert_rejected(
            f"DRIFT {key_of(row)}: golden {value_of(row)}, run {value_of(reprinted)}"
        )

    def test_unknown_metric_in_capture_is_rejected(self) -> None:
        row = "entropy\twarmup\t42"
        self.write(self.actual, passing_capture() + [row])
        self.assert_rejected(f"UNEXPECTED metric row: {row}")


if __name__ == "__main__":
    unittest.main(verbosity=2)
