#!/usr/bin/env python3
"""The `bench-determinism` gate: a captured `sag2-bench build` TSV against the golden.

    python3 tools/ci/compare_bench.py --golden <tsv> --actual <tsv> --log <err>

Exit 0 and print `GOLDEN: OK (<metrics> metrics, <headers> header lines,
<tables> table)` when the capture passes.  Exit 1 and print the reason
otherwise:

* the capture is missing or empty: `GOLDEN: FAIL - no TSV captured at
  <actual>`, then two sentences naming the reference;
* `<err>` holds no line starting with `DETERMINISM: OK`: `MISSING:
  DETERMINISM: OK (verdict in build.err)`, then `GOLDEN: FAIL - compared
  against <golden>`;
* a comparison failure: each offending line, then the `GOLDEN: FAIL - <actual>
  does not match <golden>` guidance block.

The comparison reads both files as lines and splits fields on tabs only, so a
space-separated row is not a row.  The golden must hold exactly one
`metric<TAB>repeat<TAB>value` column header, `#` header lines and rows of
exactly three fields with a non-empty `metric` and `repeat`, under unique
`metric<TAB>repeat` keys.  The capture must hold exactly one table, no
duplicate header line, no duplicate metric row, no line that is neither a `#`
header nor a three-field row, and no metric outside `KNOWN_METRICS`.  Every
golden header line must appear in it, and every golden key must be present with
an equal value, compared as the printed text.

Only machine-independent values are gated: whatever rows the golden holds,
which are counts, bytes and a repeat count.  The `wall_ms` samples and
`summary_{min,median,max,mean}` cells and the `rss_*` rows stay in the artifact,
never compared.  `# index_workers` is deliberately absent from the golden
because it follows the runner's core count.

The comparison fails closed on the capture's container as well as its values:
each failure above prints the offending line, so a stale table concatenated
after a fresh one or a row the emitter does not document cannot pass unnoticed.

Tests: `python3 tools/ci/test_compare_bench.py`.
"""

from __future__ import annotations

import argparse
from pathlib import Path
from typing import NamedTuple

COLUMN_HEADER = "metric\trepeat\tvalue"
ROW_SHAPE = "metric<TAB>repeat<TAB>value"
# The metrics `sag2-bench build --format tsv` documents.  A capture row under
# any other name is a failure: the artifact may not quietly grow a row nobody
# gates.
KNOWN_METRICS = frozenset(
    "wall_ms documents chunks freq_keys index_bytes rss_peak_kib rss_hwm_growth_kib".split()
)
VERDICT = b"DETERMINISM: OK"
GUIDANCE = (
    "A deliberate index-format change owns the golden change in the SAME commit:\n"
    "refresh it with the exact command in crates/sag2-bench/README.md, section\n"
    '"CI determinism gate". Never copy machine-dependent lines into the golden:\n'
    "wall_ms samples, wall_ms summary_{min,median,max,mean}, rss_*, or\n"
    "# index_workers (it follows the runner core count).\n"
    "If this is the first run on a new platform, that run calibrates index_bytes\n"
    "for the platform rather than proving drift: record the value, name the\n"
    "platform in the README, and refresh the golden in that same commit.\n"
    "Never weaken the gate to make it green."
).split("\n")


class Golden(NamedTuple):
    headers: list[str]  # the `#` lines, in file order
    values: dict[str, str]  # value by `metric<TAB>repeat` key, in file order
    column_headers: int
    failures: list[str]


class Capture(NamedTuple):
    headers: set[str]
    values: dict[str, str]  # value by `metric<TAB>repeat` key, in file order
    column_headers: int
    header_lines: int  # every `#` line, duplicates included
    failures: list[str]


def read_lines(path: Path) -> list[str]:
    """The file's lines.  Only a newline ends one: a stray carriage return
    stays in the last field, where it is drift instead of being trimmed away."""
    return path.read_bytes().decode("utf-8", errors="replace").split("\n")


def split_row(line: str) -> tuple[str, str] | None:
    """The row's key (`metric<TAB>repeat`) and value; None when the line is not
    a `metric<TAB>repeat<TAB>value` row."""
    fields = line.split("\t")
    if len(fields) != 3 or not fields[0] or not fields[1]:
        return None
    return f"{fields[0]}\t{fields[1]}", fields[2]


def read_golden(lines: list[str]) -> Golden:
    """The golden's table, with every malformed or repeated row as a failure."""
    headers: list[str] = []
    values: dict[str, str] = {}
    failures: list[str] = []
    column_headers = 0
    for line in lines:
        if not line:
            continue
        if line == COLUMN_HEADER:
            column_headers += 1
        elif line.startswith("#"):
            headers.append(line)
        else:
            row = split_row(line)
            if row is None:
                failures.append(
                    f"GOLDEN malformed line (tab-separated {ROW_SHAPE} required): {line}"
                )
            elif row[0] in values:
                failures.append(f"GOLDEN duplicate metric row: {row[0]}")
            else:
                values[row[0]] = row[1]
    return Golden(headers, values, column_headers, failures)


def read_capture(lines: list[str]) -> Capture:
    """The run's table, with every unrecognised or repeated line as a failure."""
    headers: set[str] = set()
    values: dict[str, str] = {}
    failures: list[str] = []
    column_headers = 0
    header_lines = 0
    for line in lines:
        if not line:
            continue
        if line == COLUMN_HEADER:
            column_headers += 1
        elif line.startswith("#"):
            if line in headers:
                failures.append(f"DUPLICATE header line: {line}")
            headers.add(line)
            header_lines += 1
        else:
            row = split_row(line)
            if row is None:
                failures.append(
                    f"UNEXPECTED line (not a # header or a tab-separated "
                    f"{ROW_SHAPE} row; the tool emits tabs, not spaces): {line}"
                )
            elif row[0] in values:
                failures.append(f"DUPLICATE metric row: {row[0]}")
            else:
                values[row[0]] = row[1]
    return Capture(headers, values, column_headers, header_lines, failures)


def compare(
    golden_lines: list[str], actual_lines: list[str], golden_path: Path, actual_path: Path
) -> tuple[int, list[str]]:
    """The comparison's exit status and the lines it prints."""
    golden = read_golden(golden_lines)
    actual = read_capture(actual_lines)
    lines = golden.failures + actual.failures
    if golden.column_headers != 1:
        lines.append(
            f"GOLDEN: {golden.column_headers} column headers (expected exactly 1)"
        )
    if actual.column_headers != 1:
        lines.append(
            f"TABLE COUNT: {actual.column_headers} column headers"
            " (expected exactly 1; a second table is rejected)"
        )
    lines.extend(
        f"MISSING header line: {header}"
        for header in golden.headers
        if header not in actual.headers
    )
    for key, want in golden.values.items():
        run = actual.values.get(key)
        if run is None:
            lines.append(f"MISSING metric: {key}")
        elif run != want:
            lines.append(f"DRIFT {key}: golden {want}, run {run}")
    lines.extend(
        f"UNEXPECTED metric row: {key}\t{value}"
        for key, value in actual.values.items()
        if key.partition("\t")[0] not in KNOWN_METRICS
    )
    if lines:
        lines.append(f"GOLDEN: FAIL - {actual_path} does not match {golden_path}")
        return 1, lines + GUIDANCE
    passed = (
        f"GOLDEN: OK ({len(golden.values)} metrics, {actual.header_lines} "
        f"header lines, {actual.column_headers} table)"
    )
    return 0, [passed]


def is_nonempty(path: Path) -> bool:
    try:
        return path.stat().st_size > 0
    except OSError:
        return False


def has_verdict(path: Path) -> bool:
    """Whether the log has a line that starts with the DETERMINISM pass mark."""
    try:
        with path.open("rb") as log:
            return any(line.startswith(VERDICT) for line in log)
    except OSError:
        return False


def run(golden: Path, actual: Path, log: Path) -> tuple[int, list[str]]:
    """The gate's exit status and the lines it prints."""
    if not is_nonempty(actual):
        return 1, [
            f"GOLDEN: FAIL - no TSV captured at {actual}",
            "The run must print exactly one table to stdout; the reference is",
            f"{golden} (see crates/sag2-bench/README.md, 'CI determinism gate').",
        ]
    if not has_verdict(log):
        return 1, [
            "MISSING: DETERMINISM: OK (verdict in build.err)",
            f"GOLDEN: FAIL - compared against {golden}",
        ]
    return compare(read_lines(golden), read_lines(actual), golden, actual)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--golden", type=Path, required=True, help="the committed golden TSV")
    parser.add_argument(
        "--actual", type=Path, required=True, help="the TSV the run printed to stdout"
    )
    parser.add_argument(
        "--log", type=Path, required=True, help="the run's stderr, carrying the DETERMINISM verdict"
    )
    args = parser.parse_args(argv)
    code, lines = run(args.golden, args.actual, args.log)
    print("\n".join(lines))
    return code


if __name__ == "__main__":
    raise SystemExit(main())
