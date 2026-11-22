#!/usr/bin/env python3
"""Compare a built index against the committed differential golden.

This is the CI half of the differential harness: it runs **no reference
implementation**, imports none of the reference's dependencies (`jieba`,
`regex`, the `sag_rank` extension), and only compares the surfaces the golden
already recorded.  `export_golden.py` is the developer half that produced
those surfaces.

Flow:

1. Validate `golden/manifest.json` and every file it lists: the manifest's
   `format`, its `selectors` block against the expected run set **in code**
   (a missing, extra or altered limit, hop, judge configuration, result qid,
   rejection probe or coverage selector is exit 3), the `selectors_sha256`
   digest, each listed file's byte count and sha256, `corpus_fingerprint`,
   `corpus_documents`/`corpus_bytes` recomputed from `corpus.jsonl`, the
   provenance in `environment`, and the directory's file set (a file the
   manifest does not list is exit 3).  A missing, extra or corrupt item is
   exit 3.
2. Build the corpus into a temporary index with
   `sag2-cli build --index-workers 4` (the manifest's pinned count).
3. Compare the build surface (`chunks`, `statistics`, `metadata.signature`,
   `match_query` expressions) with `compare.compare`.
4. Compare `sag2-bench dump` at each recorded limit with
   `compare_query.compare`, including the `#` header's parameters and the
   pruning decision (`limit >= 100`).
5. Compare `sag2-bench search-dump` for every recorded judge configuration at
   every recorded `max_hops` with `compare_judge.compare`, after asserting the
   corpus fingerprint premise.  The `defaults` configuration is run without the
   three parameter flags, so the port's own default constants are what the
   header has to report.
6. Assert the documented rejection of empty/whitespace title/text rows (the one
   shape that cannot live in a corpus that must build): exactly exit 3, the
   documented message, and no index content written.
7. Refuse a vacuous comparison: every content-bearing item must have compared
   content at least once, per the comparators' own coverage tables.
8. Refuse a golden whose wide judge record stopped binding the search loop's
   caps (protected five, `take(20)`, `rank_dpp(final[:10])`).

Exit status: `0` every compared item agrees; `1` at least one divergence (a
named item is printed once); `3` the checker cannot proceed (missing/corrupt
golden, missing binary, a dump it cannot parse, a vacuous golden, a golden that
no longer binds the caps).

`--source-golden` is the same checker for the independent `golden-source/`
tree (`plans/source-dir-reader.md` §4-5): it replays the **contentless**
(`source_dir`) fixture — `sag2-bench build --source-dir`, then `dump
--source-dir` — against the reference rows the exporter recorded, re-runs the
nine source-integrity mutation probes and the cross-query freshness probe
against the port-built index.  The
tree has its own manifest, its own selector pins and its own byte budget
(`SOURCE_SIZE_LIMIT`); no byte of the main `golden/` is involved, and the
mutation recipes and comparators are the ones `source_dir.py` defines, so the
differential run and the CI replay cannot drift apart.

Usage:

    python3 tools/differential/ci_check.py --golden tools/differential/golden
    python3 tools/differential/ci_check.py --work /tmp/golden-run  # keep dumps
    python3 tools/differential/ci_check.py --source-golden          # golden-source/
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sqlite3
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]

sys.path.insert(0, str(HERE))

import compare  # noqa: E402  - local modules after the path insert
import compare_judge  # noqa: E402
import compare_query  # noqa: E402
import contexts  # noqa: E402
import judge_port  # noqa: E402
import port  # noqa: E402
import query_port  # noqa: E402
import source_dir  # noqa: E402

DEFAULT_GOLDEN = HERE / "golden"
SOURCE_GOLDEN = HERE / "golden-source"
DEFAULT_CLI = REPO_ROOT / "target" / "release" / "sag2-cli"
DEFAULT_BENCH = REPO_ROOT / "target" / "release" / "sag2-bench"

EXIT_OK = 0
EXIT_DIVERGENCE = 1
EXIT_GOLDEN = 3

REQUIRED_FILES = (
    "corpus.jsonl",
    "queries.tsv",
    "reference/build.json",
    "reference/query.json",
    "reference/judge.json",
    "reference/context.json",
)
MANIFEST = "manifest.json"
REPORT = "report.txt"
FORMAT = 2

#: The committed directory's byte budget (`plans/context-parity.md` §6).
#: `export_golden.py` imports this before it writes anything, and
#: `validate_files` re-asserts it on the committed tree, so a golden that grows
#: past the budget is refused on both paths instead of only after a rewrite.
SIZE_LIMIT = 500 * 1024

# The expected run set, in code.  `export_golden.py` carries the same
# parametrisation independently; the checker refuses a manifest that differs in
# either direction, so a corrupted manifest cannot delete a committed stage.
EXPECTED_INDEX_WORKERS = 4
EXPECTED_QUERY_LIMITS = (100, 1)
EXPECTED_QUERY_MAX_HOPS = 1
EXPECTED_RESULT_QIDS = ("q0", "q1", "q2", "q6", "q8", "q9", "q10")
EXPECTED_JUDGE_MAX_HOPS = (0, 1, 2)
EXPECTED_JUDGE_CONFIGS = (
    {
        "name": "pinned",
        "config": {"candidate_k": 7, "seed_k": 3, "expansion_term_limit": 5},
        "qids": EXPECTED_RESULT_QIDS,
        "explicit_flags": True,
    },
    {
        "name": "defaults",
        "config": {"candidate_k": 100, "seed_k": 10, "expansion_term_limit": 20},
        "qids": ("q0", "q12"),
        "explicit_flags": False,
    },
)
EXPECTED_REJECTION_MESSAGE = "needs non-empty title and text"
EXPECTED_REJECTION_NAMES = (
    "empty-title",
    "whitespace-title",
    "empty-text",
    "whitespace-text",
)
EXPECTED_ISALNUM_CODEPOINTS = ("U+A7DC", "U+105C0")
EXPECTED_REQUIRES_NULL_PATH = True
EXPECTED_PYTHON = "3.10.18"
EXPECTED_UNICODE = "13.0.0"
EXPECTED_ENVIRONMENT_KEYS = (
    "python",
    "unicode",
    "regex",
    "sqlite",
    "jieba",
    "pyuca",
    "sum",
    "query_workers",
    "sag_rank_sha256",
    "sag_rank_source_sha256",
)
EXPECTED_REFERENCE_KEYS = ("sag2_py_sha256", "sag2_rank_py_sha256", "chunking_py_sha256")
QUERY_ENVIRONMENT_KEYS = ("seed_k", "expansion_term_limit", "collator")
JUDGE_ENVIRONMENT_KEYS = (
    "judge",
    "collator",
    "candidate_k",
    "seed_k",
    "expansion_term_limit",
    "max_hops",
)

# The caps the `defaults` judge record has to keep binding: `protected` takes
# hop 0's first five, `rank_dpp(final[:10])` truncates above ten (the hop-0
# count covers both), and hop 2's `take(20)` truncates above twenty.
BINDING_CONFIG = "defaults"
BINDING_QID = "q12"
MIN_HOP0_HITS = 11
HOP2_INCOMING_CAP = 20

#: The `source_dir` golden's own pins (`plans/source-dir-reader.md` §4-5).
#: Its manifest is independent of `golden/`: a different format number, its own
#: selectors, its own byte budget.  `export_golden.py` does not touch it;
#: `source_dir.py --export-golden` writes it and refuses to unless the port
#: already reproduces every row.
SOURCE_FORMAT = 1
SOURCE_SIZE_LIMIT = 192 * 1024
EXPECTED_SOURCE_LIMIT = source_dir.LIMIT
EXPECTED_SOURCE_MAX_HOPS = source_dir.MAX_HOPS
EXPECTED_SOURCE_INDEX_WORKERS = 1
EXPECTED_SOURCE_CHUNK_CHARS = source_dir.CHUNK_CHARS
EXPECTED_SOURCE_QIDS = tuple(qid for qid, _ in source_dir.QUERIES)
EXPECTED_SOURCE_PROBES = tuple(
    (probe["name"], probe["port"], probe["reference"]) for probe in source_dir.PROBES
)
SOURCE_REQUIRED_FILES = (
    "corpus.jsonl",
    "queries.tsv",
    "reference/build.json",
    "reference/read.json",
)
SOURCE_ENVIRONMENT_KEYS = ("python", "unicode", "sqlite", "reference")
SOURCE_REFERENCE_KEYS = ("sag2_py_sha256", "chunking_py_sha256")


class GoldenError(RuntimeError):
    """The golden is missing, corrupt or insufficient; the checker cannot run."""


# --------------------------------------------------------------------------
# Golden validation


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def display(value) -> str:
    text = repr(value)
    return text if len(text) <= 200 else f"{text[:200]}... ({len(text)} chars)"


def read_json(path: Path, what: str):
    try:
        data = path.read_bytes()
    except FileNotFoundError as error:
        raise GoldenError(f"the golden is missing {what}: {path}") from error
    except OSError as error:
        raise GoldenError(f"the golden's {what} is unreadable: {path}: {error}") from error
    try:
        return json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise GoldenError(f"the golden's {what} is unreadable: {path}: {error}") from error


def parse_payload(name: str, data: bytes):
    try:
        return json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise GoldenError(f"the golden's {name} is unreadable: {error}") from error


def expected_selectors() -> dict:
    """The run set CI executes, mirrored from `export_golden.selectors()`."""
    return {
        "index_workers": EXPECTED_INDEX_WORKERS,
        "query_limits": list(EXPECTED_QUERY_LIMITS),
        "query_max_hops": EXPECTED_QUERY_MAX_HOPS,
        "result_qids": list(EXPECTED_RESULT_QIDS),
        "judge_max_hops": list(EXPECTED_JUDGE_MAX_HOPS),
        "judge_configs": [
            {
                "name": record["name"],
                "config": dict(record["config"]),
                "qids": list(record["qids"]),
                "explicit_flags": record["explicit_flags"],
            }
            for record in EXPECTED_JUDGE_CONFIGS
        ],
        "rejections": {
            "message": EXPECTED_REJECTION_MESSAGE,
            "names": list(EXPECTED_REJECTION_NAMES),
        },
        "coverage": {
            "isalnum_codepoints": list(EXPECTED_ISALNUM_CODEPOINTS),
            "requires_null_path": EXPECTED_REQUIRES_NULL_PATH,
        },
        "context": {
            "config": dict(contexts.CONTEXT_CONFIG),
            "qid": contexts.GOLDEN_QID,
            "cells": contexts.selector_cells(),
        },
    }


def selectors_digest(value: dict) -> str:
    canonical = json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    return sha256(canonical.encode("utf-8"))


def selector_differences(actual, expected: dict) -> list[str]:
    """Every way `actual` differs from the expected run set, both directions."""
    if not isinstance(actual, dict):
        return [f"selectors is {type(actual).__name__}, not a JSON object"]
    problems: list[str] = []
    for key, value in expected.items():
        if key not in actual:
            problems.append(f"selectors.{key} is missing")
        elif actual[key] != value:
            problems.append(f"selectors.{key} is {display(actual[key])}, expected {display(value)}")
    for key in actual:
        if key not in expected:
            problems.append(f"selectors.{key} is not part of the expected run set")
    return problems


def require_hex(value, what: str) -> None:
    if not isinstance(value, str) or len(value) != 64 or any(
        character not in "0123456789abcdef" for character in value
    ):
        raise GoldenError(f"the golden's {what} is not a sha256: {value!r}")


def require_text(value, what: str) -> None:
    if not isinstance(value, str) or not value:
        raise GoldenError(f"the golden's {what} is not a non-empty string: {value!r}")


def load_manifest(root: Path) -> dict:
    manifest = read_json(root / MANIFEST, "manifest")
    if not isinstance(manifest, dict):
        raise GoldenError("the golden's manifest is not a JSON object")
    if manifest.get("format") != FORMAT:
        raise GoldenError(
            f"the golden's manifest format is {manifest.get('format')!r}, "
            f"this checker reads {FORMAT}"
        )
    for key in (
        "corpus_fingerprint",
        "corpus_documents",
        "corpus_bytes",
        "selectors",
        "selectors_sha256",
        "environment",
        "classes",
        "files",
        "rejections",
    ):
        if key not in manifest:
            raise GoldenError(f"the golden's manifest is missing {key!r}")

    selectors = manifest["selectors"]
    if not isinstance(selectors, dict):
        raise GoldenError(
            f"the golden's manifest selectors are {type(selectors).__name__}, not a JSON object"
        )
    if manifest["selectors_sha256"] != selectors_digest(selectors):
        raise GoldenError(
            "the golden's manifest selectors_sha256 does not match its selectors block: "
            f"{manifest['selectors_sha256']} != {selectors_digest(selectors)}"
        )
    problems = selector_differences(selectors, expected_selectors())
    if problems:
        raise GoldenError("the golden's manifest selectors disagree with the expected run set: " + "; ".join(problems))
    return manifest


def validate_files(root: Path, manifest: dict) -> dict[str, bytes]:
    entries = manifest["files"]
    if not isinstance(entries, list) or not entries:
        raise GoldenError("the golden's manifest lists no files")
    payloads: dict[str, bytes] = {}
    for entry in entries:
        if not isinstance(entry, dict) or not {"path", "bytes", "sha256"} <= set(entry):
            raise GoldenError(f"a manifest file entry is malformed: {display(entry)}")
        name = entry["path"]
        if not isinstance(name, str) or Path(name).is_absolute() or ".." in Path(name).parts:
            raise GoldenError(f"a manifest file path escapes the golden: {name!r}")
        if not isinstance(entry["bytes"], int) or isinstance(entry["bytes"], bool):
            raise GoldenError(f"the manifest byte count for {name} is not an integer: {entry['bytes']!r}")
        require_hex(entry["sha256"], f"sha256 for {name}")
        if name in payloads:
            raise GoldenError(f"the manifest lists {name} twice")
        path = root / name
        try:
            data = path.read_bytes()
        except FileNotFoundError as error:
            raise GoldenError(f"the golden is missing the item {name}") from error
        except OSError as error:
            raise GoldenError(f"the golden item {name} is unreadable: {error}") from error
        if len(data) != entry["bytes"]:
            raise GoldenError(
                f"the golden item {name} is {len(data)} bytes, the manifest says "
                f"{entry['bytes']}"
            )
        actual = sha256(data)
        if actual != entry["sha256"]:
            raise GoldenError(
                f"the golden item {name} has sha256 {actual}, the manifest says "
                f"{entry['sha256']}"
            )
        payloads[name] = data

    missing = [name for name in REQUIRED_FILES if name not in payloads]
    if missing:
        raise GoldenError(f"the golden's manifest does not cover {missing}")
    extra = sorted(set(payloads) - set(REQUIRED_FILES))
    if extra:
        raise GoldenError(f"the golden's manifest lists files that are not part of the golden: {extra}")

    listed = set(payloads) | {MANIFEST}
    on_disk = {
        path.relative_to(root).as_posix() for path in root.rglob("*") if path.is_file()
    }
    stale = sorted(on_disk - listed)
    if stale:
        raise GoldenError(
            f"the golden holds {len(stale)} file(s) the manifest does not list: {stale}"
        )
    total = sum(len(data) for data in payloads.values()) + (root / MANIFEST).stat().st_size
    if total > SIZE_LIMIT:
        raise GoldenError(
            f"the golden is {total} bytes, over the {SIZE_LIMIT}-byte budget"
        )
    return payloads


def parse_queries(data: bytes) -> list[tuple[str, str]]:
    rows: list[tuple[str, str]] = []
    seen: set[str] = set()
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise GoldenError(f"queries.tsv is not UTF-8: {error}") from error
    for number, line in enumerate(text.splitlines(), start=1):
        if not line:
            continue
        fields = line.split("\t")
        if len(fields) != 2:
            raise GoldenError(f"queries.tsv line {number} is not `qid<TAB>query`: {line!r}")
        qid, query = fields[0].strip(), fields[1].strip()
        if not qid:
            raise GoldenError(f"queries.tsv line {number} has an empty qid")
        if qid in seen:
            raise GoldenError(f"queries.tsv line {number} repeats qid {qid!r}")
        seen.add(qid)
        rows.append((qid, query))
    if not rows:
        raise GoldenError("queries.tsv holds no query rows")
    return rows


def parse_corpus(data: bytes) -> list[dict]:
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError as error:
        raise GoldenError(f"corpus.jsonl is not UTF-8: {error}") from error
    rows: list[dict] = []
    for number, line in enumerate(text.splitlines(), start=1):
        if not line:
            continue
        try:
            row = json.loads(line)
        except json.JSONDecodeError as error:
            raise GoldenError(f"corpus.jsonl line {number} is unreadable: {error}") from error
        if not isinstance(row, dict):
            raise GoldenError(f"corpus.jsonl line {number} is not a JSON object")
        rows.append(row)
    if not rows:
        raise GoldenError("corpus.jsonl holds no rows")
    return rows


def check_coverage(rows: list[dict], coverage: dict) -> None:
    """The corpus must keep the classes the build surfaces encode."""
    if not isinstance(coverage, dict):
        raise GoldenError(f"the manifest's coverage selectors are {display(coverage)}")
    codepoints = coverage.get("isalnum_codepoints")
    if not isinstance(codepoints, list) or not codepoints:
        raise GoldenError("the manifest records no isalnum coverage codepoints")
    text = "\n".join(
        str(row.get("title", "")) + "\n" + str(row.get("text", "")) for row in rows
    )
    for name in codepoints:
        if not isinstance(name, str) or not name.startswith("U+"):
            raise GoldenError(f"the coverage codepoint {display(name)} is not `U+XXXX`")
        try:
            character = chr(int(name[2:], 16))
        except ValueError as error:
            raise GoldenError(f"the coverage codepoint {name!r} is not hexadecimal") from error
        if character not in text:
            raise GoldenError(
                f"the corpus no longer contains {name}; the build surfaces cannot "
                "encode the isalnum class it pins"
            )
    if coverage.get("requires_null_path"):
        if not any("path" in row and row["path"] is None for row in rows):
            raise GoldenError("the corpus no longer holds a row with a present `path: null`")


def check_environment(manifest: dict) -> None:
    environment = manifest["environment"]
    if not isinstance(environment, dict):
        raise GoldenError(
            f"the golden's environment is {type(environment).__name__}, not a JSON object"
        )
    missing = [key for key in EXPECTED_ENVIRONMENT_KEYS if key not in environment]
    if missing:
        raise GoldenError(f"the golden's environment is missing {missing}")
    extra = sorted(set(environment) - set(EXPECTED_ENVIRONMENT_KEYS) - {"reference"})
    if extra:
        raise GoldenError(f"the golden's environment carries unknown keys: {extra}")
    if environment["python"] != EXPECTED_PYTHON:
        raise GoldenError(
            f"the golden's environment.python is {environment['python']!r}, this "
            f"checker pins {EXPECTED_PYTHON!r}"
        )
    if environment["unicode"] != EXPECTED_UNICODE:
        raise GoldenError(
            f"the golden's environment.unicode is {environment['unicode']!r}, this "
            f"checker pins {EXPECTED_UNICODE!r}"
        )
    for key in ("regex", "sqlite", "jieba", "pyuca", "sum"):
        require_text(environment[key], f"environment.{key}")
    if environment["query_workers"] != 1:
        raise GoldenError(
            f"the golden's environment.query_workers is {environment['query_workers']!r}, "
            "expected 1"
        )
    require_hex(environment["sag_rank_sha256"], "environment.sag_rank_sha256")
    require_hex(environment["sag_rank_source_sha256"], "environment.sag_rank_source_sha256")
    reference = environment.get("reference")
    if not isinstance(reference, dict):
        raise GoldenError("the golden's environment.reference is not a JSON object")
    missing = [key for key in EXPECTED_REFERENCE_KEYS if key not in reference]
    if missing:
        raise GoldenError(f"the golden's environment.reference is missing {missing}")
    extra = sorted(set(reference) - set(EXPECTED_REFERENCE_KEYS))
    if extra:
        raise GoldenError(f"the golden's environment.reference carries unknown keys: {extra}")
    for key in EXPECTED_REFERENCE_KEYS:
        require_hex(reference[key], f"environment.reference.{key}")


def check_classes(manifest: dict) -> None:
    classes = manifest.get("classes")
    if not isinstance(classes, dict):
        raise GoldenError("the golden's manifest carries no `classes` block")
    isalnum = classes.get("isalnum")
    if not isinstance(isalnum, dict) or isalnum.get("codepoints") != list(
        EXPECTED_ISALNUM_CODEPOINTS
    ):
        raise GoldenError(
            "the golden's classes.isalnum codepoints are "
            f"{display(isalnum.get('codepoints') if isinstance(isalnum, dict) else isalnum)}, "
            f"expected {list(EXPECTED_ISALNUM_CODEPOINTS)}"
        )
    require_text(isalnum.get("decides"), "classes.isalnum.decides")


def load_query_stage(query, selectors: dict) -> None:
    if not isinstance(query, dict):
        raise GoldenError(
            f"reference/query.json is {type(query).__name__}, not a JSON object"
        )
    recorded = set(query)
    expected = {str(limit) for limit in selectors["query_limits"]}
    if recorded != expected:
        raise GoldenError(
            "reference/query.json records limits "
            f"{sorted(recorded)}, the selectors replay {sorted(expected)}"
        )
    result_qids = set(selectors["result_qids"])
    for key in sorted(recorded):
        entry = query[key]
        if not isinstance(entry, dict) or not {"queries", "environment"} <= set(entry):
            raise GoldenError(f"reference/query.json limit {key} is malformed")
        if not isinstance(entry["queries"], dict):
            raise GoldenError(f"reference/query.json limit {key}'s queries are not an object")
        if set(entry["queries"]) != result_qids:
            raise GoldenError(
                f"reference/query.json limit {key} records qids "
                f"{sorted(entry['queries'])}, the selectors replay {sorted(result_qids)}"
            )
        environment = entry["environment"]
        if not isinstance(environment, dict) or set(environment) != set(QUERY_ENVIRONMENT_KEYS):
            raise GoldenError(
                f"reference/query.json limit {key}'s environment is {display(environment)}"
            )


def load_judge_stage(judge, selectors: dict, fingerprint: str) -> list[dict]:
    if not isinstance(judge, dict) or "configs" not in judge:
        raise GoldenError("reference/judge.json is not an object with `configs`")
    if judge.get("corpus_fingerprint") != fingerprint:
        raise GoldenError(
            "reference/judge.json certifies another corpus: "
            f"{judge.get('corpus_fingerprint')} != {fingerprint}"
        )
    configs = judge["configs"]
    if not isinstance(configs, list):
        raise GoldenError("reference/judge.json's `configs` is not a list")
    recorded = {}
    for entry in configs:
        if not isinstance(entry, dict) or not {"name", "config", "qids", "hops"} <= set(entry):
            raise GoldenError(f"reference/judge.json configuration is malformed: {display(entry)}")
        name = entry["name"]
        if not isinstance(name, str) or name in recorded:
            raise GoldenError(f"reference/judge.json repeats configuration {name!r}")
        recorded[name] = entry
    expected = {record["name"]: record for record in EXPECTED_JUDGE_CONFIGS}
    if set(recorded) != set(expected):
        raise GoldenError(
            "reference/judge.json records judge configurations "
            f"{sorted(recorded)}, the selectors replay {sorted(expected)}"
        )
    hops = [str(hop) for hop in selectors["judge_max_hops"]]
    ordered: list[dict] = []
    for name, record in expected.items():
        entry = recorded[name]
        if entry["config"] != record["config"]:
            raise GoldenError(
                f"reference/judge.json configuration {name!r} is {display(entry['config'])}, "
                f"the selectors replay {display(record['config'])}"
            )
        if entry["qids"] != list(record["qids"]):
            raise GoldenError(
                f"reference/judge.json configuration {name!r} replays "
                f"{display(entry['qids'])}, the selectors replay {list(record['qids'])}"
            )
        if entry.get("explicit_flags") is not record["explicit_flags"]:
            raise GoldenError(
                f"reference/judge.json configuration {name!r} explicit_flags is "
                f"{display(entry.get('explicit_flags'))}, expected {record['explicit_flags']}"
            )
        recorded_hops = entry["hops"]
        if not isinstance(recorded_hops, dict) or set(recorded_hops) != set(hops):
            raise GoldenError(
                f"reference/judge.json configuration {name!r} records hops "
                f"{sorted(recorded_hops) if isinstance(recorded_hops, dict) else recorded_hops}, "
                f"the selectors replay {hops}"
            )
        for hop in hops:
            hop_entry = recorded_hops[hop]
            if not isinstance(hop_entry, dict) or not {"queries", "environment"} <= set(hop_entry):
                raise GoldenError(
                    f"reference/judge.json configuration {name!r} hop {hop} is malformed"
                )
            if set(hop_entry["queries"]) != set(record["qids"]):
                raise GoldenError(
                    f"reference/judge.json configuration {name!r} hop {hop} records qids "
                    f"{sorted(hop_entry['queries'])}, the selectors replay {list(record['qids'])}"
                )
            environment = hop_entry["environment"]
            if not isinstance(environment, dict) or set(environment) != set(JUDGE_ENVIRONMENT_KEYS):
                raise GoldenError(
                    f"reference/judge.json configuration {name!r} hop {hop}'s environment "
                    f"is {display(environment)}"
                )
            for key in ("candidate_k", "seed_k", "expansion_term_limit"):
                if environment[key] != record["config"][key]:
                    raise GoldenError(
                        f"reference/judge.json configuration {name!r} hop {hop}'s "
                        f"environment.{key} is {environment[key]!r}, the configuration "
                        f"says {record['config'][key]!r}"
                    )
            if environment["max_hops"] != int(hop):
                raise GoldenError(
                    f"reference/judge.json configuration {name!r} hop {hop}'s "
                    f"environment.max_hops is {environment['max_hops']!r}"
                )
        ordered.append(entry)
    return ordered


def load_context_stage(context, selectors: dict, fingerprint: str) -> dict:
    """Validate `reference/context.json` against the pinned cell matrix.

    The cell list and every cell's `max_hops`/branch expectation must equal
    `contexts.selector_cells()` in both directions (a dropped, added or
    re-specified cell is exit 3), the document must certify the golden corpus,
    and every payload's `state_sha256` must be the sha256 of its `state` — the
    committed strings are re-hashed here, so an edited dump is caught before a
    single comparison runs.
    """
    import hashlib

    if not isinstance(context, dict):
        raise GoldenError(
            f"reference/context.json is {type(context).__name__}, not a JSON object"
        )
    if context.get("corpus_fingerprint") != fingerprint:
        raise GoldenError(
            "reference/context.json certifies another corpus: "
            f"{context.get('corpus_fingerprint')} != {fingerprint}"
        )
    expected = selectors["context"]
    if context.get("config") != expected["config"]:
        raise GoldenError(
            f"reference/context.json config is {display(context.get('config'))}, "
            f"the selectors replay {display(expected['config'])}"
        )
    if context.get("qid") != expected["qid"]:
        raise GoldenError(
            f"reference/context.json qid is {display(context.get('qid'))}, the "
            f"selectors replay {display(expected['qid'])}"
        )
    require_text(context.get("query"), "reference/context.json query")
    require_text(context.get("collator"), "reference/context.json collator")
    cells = context.get("cells")
    if not isinstance(cells, list):
        raise GoldenError("reference/context.json's `cells` is not a list")
    names = [cell.get("name") if isinstance(cell, dict) else None for cell in cells]
    expected_cells = expected["cells"]
    if names != [cell["name"] for cell in expected_cells]:
        raise GoldenError(
            f"reference/context.json records cells {names}, the selectors replay "
            f"{[cell['name'] for cell in expected_cells]}"
        )
    records: dict[str, dict] = {}
    guard_cells: list[dict] = []
    for cell, spec in zip(cells, expected_cells):
        if not isinstance(cell, dict) or not {
            "name",
            "qid",
            "max_hops",
            "branch",
            "context",
            "queries",
        } <= set(cell):
            raise GoldenError(f"a context cell is malformed: {display(cell)}")
        if cell["qid"] != expected["qid"]:
            raise GoldenError(
                f"context cell {cell['name']!r} replays {cell['qid']!r}, not "
                f"{expected['qid']!r}"
            )
        if cell["max_hops"] != spec["max_hops"]:
            raise GoldenError(
                f"context cell {cell['name']!r} runs at max_hops "
                f"{cell['max_hops']!r}, the selectors say {spec['max_hops']!r}"
            )
        if cell["branch"] != spec["branch"]:
            raise GoldenError(
                f"context cell {cell['name']!r} branch is "
                f"{display(cell['branch'])}, the selectors say "
                f"{display(spec['branch'])}"
            )
        if cell["context"] is None and cell["name"] != "none":
            raise GoldenError(f"context cell {cell['name']!r} has no context")
        assertions = cell.get("assertions")
        if not isinstance(assertions, dict):
            raise GoldenError(
                f"context cell {cell['name']!r}'s assertions are malformed"
            )
        branch = dict(spec["branch"])
        if "merge" in assertions:
            merge = assertions["merge"]
            if not isinstance(merge, dict) or not {"hop", "passage_ids"} <= set(merge):
                raise GoldenError(
                    f"context cell {cell['name']!r}'s merge assertions are malformed"
                )
            branch["merge"] = merge
        guard_cells.append(
            {
                "name": cell["name"],
                "max_hops": cell["max_hops"],
                "branch": branch,
                "context": cell["context"],
            }
        )
        queries = cell["queries"]
        if not isinstance(queries, dict) or set(queries) != {expected["qid"]}:
            raise GoldenError(
                f"context cell {cell['name']!r} records queries "
                f"{sorted(queries) if isinstance(queries, dict) else queries}, "
                f"expected [{expected['qid']!r}]"
            )
        record = queries[expected["qid"]]
        if not isinstance(record, dict) or not {
            "qid",
            "query",
            "error",
            "payloads",
            "baseline",
            "candidates",
            "trace",
            "pool_ids",
            "pool_values",
            "evidence",
            "usage",
            "algorithm",
        } <= set(record):
            raise GoldenError(
                f"context cell {cell['name']!r}'s record is malformed"
            )
        if record["qid"] != expected["qid"] or record["query"] != context["query"]:
            raise GoldenError(
                f"context cell {cell['name']!r}'s record names "
                f"{record['qid']!r}/{record['query']!r}"
            )
        if not isinstance(record["payloads"], list):
            raise GoldenError(
                f"context cell {cell['name']!r}'s payloads are not a list"
            )
        for hop, payload in enumerate(record["payloads"]):
            if not isinstance(payload, dict) or not {
                "state",
                "state_sha256",
                "questions",
                "heading",
                "batches",
            } <= set(payload):
                raise GoldenError(
                    f"context cell {cell['name']!r} hop {hop}'s payload is malformed"
                )
            require_text(payload["state"], "a payload state")
            require_text(payload["questions"], "a payload question set")
            digest = hashlib.sha256(payload["state"].encode("utf-8")).hexdigest()
            if payload["state_sha256"] != digest:
                raise GoldenError(
                    f"context cell {cell['name']!r} hop {hop}'s state_sha256 is "
                    f"{payload['state_sha256']!r}, the state hashes to {digest!r}"
                )
            try:
                questions = json.loads(payload["questions"])
            except json.JSONDecodeError as error:
                raise GoldenError(
                    f"context cell {cell['name']!r} hop {hop}'s questions are not "
                    f"JSON: {error}"
                ) from error
            if not isinstance(questions, dict) or not questions:
                raise GoldenError(
                    f"context cell {cell['name']!r} hop {hop} carries no question"
                )
            if not isinstance(payload["heading"], list) or len(payload["heading"]) != len(
                questions
            ):
                raise GoldenError(
                    f"context cell {cell['name']!r} hop {hop}'s heading flags do "
                    "not match its questions"
                )
        if record["payloads"] and len(record["payloads"]) != len(record["pool_ids"]):
            raise GoldenError(
                f"context cell {cell['name']!r} records "
                f"{len(record['payloads'])} payload(s) for "
                f"{len(record['pool_ids'])} judge round(s)"
            )
        records[cell["name"]] = record
    try:
        branches = contexts.check_branches(guard_cells, records)
    except contexts.BranchError as error:
        raise GoldenError(
            f"the committed context matrix no longer exercises its branches: {error}"
        ) from error
    if context.get("branches") != branches:
        raise GoldenError(
            "reference/context.json records different branch measurements than "
            f"the matrix produces: {display(context.get('branches'))} != "
            f"{display(branches)}"
        )
    return {
        "document": context,
        "cells": cells,
        "guard_cells": guard_cells,
        "records": records,
        "branches": branches,
    }


def load_golden(root: Path) -> dict:
    manifest = load_manifest(root)
    payloads = validate_files(root, manifest)
    selectors = manifest["selectors"]

    corpus = payloads["corpus.jsonl"]
    fingerprint = sha256(corpus)
    if manifest["corpus_fingerprint"] != fingerprint:
        raise GoldenError(
            "the golden's corpus_fingerprint does not match its corpus.jsonl: "
            f"{manifest['corpus_fingerprint']} != {fingerprint}"
        )
    rows = parse_corpus(corpus)
    if manifest["corpus_documents"] != len(rows):
        raise GoldenError(
            f"the golden's corpus_documents is {manifest['corpus_documents']!r}, "
            f"corpus.jsonl holds {len(rows)}"
        )
    if manifest["corpus_bytes"] != len(corpus):
        raise GoldenError(
            f"the golden's corpus_bytes is {manifest['corpus_bytes']!r}, "
            f"corpus.jsonl is {len(corpus)}"
        )
    check_coverage(rows, selectors["coverage"])
    check_environment(manifest)
    check_classes(manifest)

    queries = parse_queries(payloads["queries.tsv"])
    by_qid = dict(queries)
    for qid in selectors["result_qids"] + list(
        qid for record in selectors["judge_configs"] for qid in record["qids"]
    ):
        if qid not in by_qid:
            raise GoldenError(f"the selectors replay {qid}, which is not in queries.tsv")

    build = parse_payload("reference/build.json", payloads["reference/build.json"])
    if not isinstance(build, dict):
        raise GoldenError("reference/build.json is not a JSON object")
    for key in ("signature", "chunks", "documents", "freq_keys", "statistics", "match_query"):
        if key not in build:
            raise GoldenError(f"reference/build.json is missing {key!r}")
    if set(build["match_query"]) != {query for _, query in queries}:
        recorded = sorted(set(build["match_query"]) - {query for _, query in queries})
        expected = sorted({query for _, query in queries} - set(build["match_query"]))
        raise GoldenError(
            "reference/build.json expressions disagree with queries.tsv: "
            f"{len(recorded)} not in queries.tsv, {len(expected)} missing"
        )
    if not isinstance(build["documents"], int):
        raise GoldenError(f"reference/build.json's documents is {display(build['documents'])}")

    query = parse_payload("reference/query.json", payloads["reference/query.json"])
    load_query_stage(query, selectors)

    judge = parse_payload("reference/judge.json", payloads["reference/judge.json"])
    judge_configs = load_judge_stage(judge, selectors, fingerprint)

    context = parse_payload(
        "reference/context.json", payloads["reference/context.json"]
    )
    context_stage = load_context_stage(context, selectors, fingerprint)

    rejections = manifest["rejections"]
    if not isinstance(rejections, dict) or not isinstance(rejections.get("rows"), list):
        raise GoldenError("the manifest's rejection probes are malformed")
    if rejections.get("message") != EXPECTED_REJECTION_MESSAGE:
        raise GoldenError(
            f"the manifest's rejection message is {rejections.get('message')!r}, "
            f"expected {EXPECTED_REJECTION_MESSAGE!r}"
        )
    names = []
    for probe in rejections["rows"]:
        if not isinstance(probe, dict) or not {"name", "row"} <= set(probe):
            raise GoldenError(f"a rejection probe is malformed: {display(probe)}")
        if not isinstance(probe["row"], dict):
            raise GoldenError(f"rejection probe {display(probe.get('name'))} has no row object")
        names.append(probe["name"])
    if names != list(EXPECTED_REJECTION_NAMES):
        raise GoldenError(
            f"the manifest's rejection probes are {names}, expected "
            f"{list(EXPECTED_REJECTION_NAMES)}"
        )

    return {
        "root": root,
        "manifest": manifest,
        "corpus": corpus,
        "fingerprint": fingerprint,
        "queries": queries,
        "result_queries": [(qid, by_qid[qid]) for qid in selectors["result_qids"]],
        "selectors": selectors,
        "build": build,
        "query": query,
        "judge": judge,
        "judge_configs": judge_configs,
        "context": context_stage,
        "rejections": rejections,
    }


# --------------------------------------------------------------------------
# Port surfaces (separate functions so the mutation tests can inject one)


def build_index(cli: Path, corpus: Path, index: Path, workers: int):
    return port.run_build(cli, corpus, index, index_workers=workers)


def build_surface(cli: Path, index: Path, queries: list[str]) -> dict:
    return port.dump(cli, index, queries)


def query_surface(
    bench: Path, index: Path, queries: Path, limit: int, max_hops: int, texts: dict
) -> dict:
    return query_port.dump(bench, index, queries, limit, max_hops, texts)


def judge_surface(
    bench: Path,
    index: Path,
    queries: Path,
    max_hops: int,
    config: dict,
    texts: dict,
    explicit_flags: bool,
    context: Path | None = None,
) -> dict:
    return judge_port.dump(
        bench,
        index,
        queries,
        max_hops,
        config,
        texts,
        explicit_flags=explicit_flags,
        context=context,
    )


# --------------------------------------------------------------------------
# Comparison


def divergence_line(divergence: dict, side: str = "DIVERGENCE") -> str:
    """One divergence, formatted once: the comparators already store displays."""
    location = divergence.get("context", "")
    query = divergence.get("query", "")
    suffix = f" [{query}]" if query else ""
    if location:
        suffix += f" ({location})"
    golden_label = "golden" if side == "DIVERGENCE" else "reference"
    return (
        f"{side} {divergence['item']}{suffix}: {golden_label}={divergence.get('expected', '')} "
        f"port={divergence.get('actual', '')}"
    )


def index_content(path: Path) -> dict:
    """The tables and `metadata` row count of the index the build left behind."""
    if not path.exists():
        return {"tables": [], "metadata_rows": 0}
    try:
        db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    except sqlite3.Error:
        return {"tables": None, "metadata_rows": None}
    try:
        tables = [
            row[0] for row in db.execute("SELECT name FROM sqlite_master WHERE type='table'")
        ]
        rows = (
            db.execute("SELECT COUNT(*) FROM metadata").fetchone()[0]
            if "metadata" in tables
            else 0
        )
    except sqlite3.Error:
        return {"tables": None, "metadata_rows": None}
    finally:
        db.close()
    return {"tables": tables, "metadata_rows": rows}


def check_rejections(golden: dict, cli: Path, work: Path) -> list[dict]:
    """The documented rejection of empty/whitespace title and text.

    These rows cannot sit in `corpus.jsonl` (a corpus that must build), so the
    shape is carried here: exactly exit `3`, the `BuildError::EmptyDocument`
    message, and no index content written (no `chunks` table, no `metadata`
    row).  A panic (101), a usage error (2) and a clean exit are all
    divergences.  The expected probe set is pinned in code; a probe that does
    not run is a golden error, not a silent skip.
    """
    workers = golden["selectors"]["index_workers"]
    message = golden["rejections"]["message"]
    probes = golden["rejections"]["rows"]
    if not probes:
        raise GoldenError("the manifest's rejection probe set is empty")
    divergences = []
    ran: list[str] = []
    for position, probe in enumerate(probes):
        name = probe["name"]
        ran.append(name)
        corpus = work / f"reject-{position}.jsonl"
        corpus.write_text(
            json.dumps(probe["row"], ensure_ascii=False, separators=(",", ":")) + "\n",
            encoding="utf-8",
        )
        index = work / f"reject-{position}.sqlite"
        for stale in (index, Path(f"{index}-journal")):
            if stale.exists():
                stale.unlink()
        completed = build_index(cli, corpus, index, workers)
        output = completed.stderr or completed.stdout
        state = index_content(index)
        accepted = (
            completed.returncode != port.REJECTION_EXIT
            or message not in output
            or state["tables"] is None
            or "chunks" in state["tables"]
            or state["metadata_rows"] != 0
        )
        if accepted:
            divergences.append(
                {
                    "item": f"build.rejection.{name}",
                    "query": "",
                    "context": "",
                    "expected": display(
                        f"exit {port.REJECTION_EXIT} with {message!r}, no chunks table, "
                        "no metadata row"
                    ),
                    "actual": display(
                        f"exit {completed.returncode}: {output.strip()!r} "
                        f"(tables: {state['tables'] or 'none'}, "
                        f"metadata rows: {state['metadata_rows']})"
                    ),
                }
            )
    if ran != list(EXPECTED_REJECTION_NAMES):
        raise GoldenError(
            f"the rejection probes that ran are {ran}, expected "
            f"{list(EXPECTED_REJECTION_NAMES)}"
        )
    return divergences


def refuse_vacuous(stage: str, missing: dict) -> None:
    """A stage that compared nothing is a golden defect, not agreement."""
    if missing:
        raise GoldenError(
            f"the {stage} comparison is vacuous; these items never saw content: "
            + ", ".join(f"{item} ({count} empty)" for item, count in sorted(missing.items()))
        )


def exemption_set(hops) -> set[str]:
    """The judge items that legitimately stay empty at these recorded hops."""
    exempt = set()
    if not any(hop > 0 for hop in hops):
        exempt = {
            compare_judge.retrieval_item("terms"),
            compare_judge.retrieval_item("term_scores"),
            compare_judge.retrieval_item("expansion_queries"),
            compare_judge.judge_item("evidence_ids"),
        }
    if not any(hop >= 2 for hop in hops):
        exempt.add(compare_judge.EVIDENCE_RECORDS)
    return exempt


def binding_counts(record: dict) -> dict:
    """The caps the wide judge record has to keep binding (see export_golden)."""
    retrievals = {
        entry["record"]["hop"]: entry["record"]
        for entry in record.get("trace") or []
        if entry.get("kind") == "retrieval"
    }
    pools = record.get("pool_ids") or []
    scored_before: set = set()
    for pool in pools[:2]:
        scored_before.update(pool)
    kept = sum(1 for chunk in pools[2] if chunk not in scored_before) if len(pools) > 2 else 0
    return {
        "hop0": len(record.get("baseline") or []),
        "hop2": (retrievals.get(2) or {}).get("count", 0),
        "kept": kept,
        "final": len(record.get("candidates") or []),
    }


def check_bindings(golden: dict) -> dict:
    """Refuse a golden whose wide record no longer exercises the loop's caps."""
    record = None
    for entry in golden["judge_configs"]:
        if entry["name"] == BINDING_CONFIG:
            hop = str(max(int(key) for key in entry["hops"]))
            record = entry["hops"][hop]["queries"][BINDING_QID]
            break
    if record is None:  # pragma: no cover - the selectors pin the config
        raise GoldenError(f"the golden has no {BINDING_CONFIG!r} judge record")
    counts = binding_counts(record)
    problems = []
    if counts["hop0"] < MIN_HOP0_HITS:
        problems.append(f"hop0 {counts['hop0']} < {MIN_HOP0_HITS}")
    if counts["hop2"] <= HOP2_INCOMING_CAP:
        problems.append(f"hop2 {counts['hop2']} <= {HOP2_INCOMING_CAP}")
    if counts["kept"] != HOP2_INCOMING_CAP:
        problems.append(f"kept {counts['kept']} != {HOP2_INCOMING_CAP}")
    if counts["final"] <= 10:
        problems.append(f"final {counts['final']} <= 10")
    if problems:
        raise GoldenError(
            f"the golden's {BINDING_CONFIG} judge record for {BINDING_QID} no longer binds "
            "the search caps: " + "; ".join(problems)
        )
    return counts


def run_all(jobs: list) -> list:
    """Run independent port dumps concurrently, results in submission order.

    Each dump is a separate process reading the same built index; running them
    at once changes nothing about their bytes, and the comparisons below stay
    serial and in the declared order, so the report is deterministic.
    """
    import concurrent.futures

    if len(jobs) <= 1:
        return [job() for job in jobs]
    with concurrent.futures.ThreadPoolExecutor(
        max_workers=min(8, len(jobs))
    ) as pool:
        futures = [pool.submit(job) for job in jobs]
        return [future.result() for future in futures]


def write_surface(work: Path, name: str, surface) -> None:
    path = work / "port" / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(surface, ensure_ascii=False, sort_keys=True, indent=1) + "\n",
        encoding="utf-8",
    )


def write_queries(path: Path, queries: list[tuple[str, str]]) -> None:
    path.write_text("".join(f"{qid}\t{query}\n" for qid, query in queries), encoding="utf-8")


def _chain_evidence(context: dict | None) -> list[dict]:
    """A chain context's evidence in order, as the printable drift row.

    Order is the signal: turn 1's candidate order becomes turn 2's merged
    evidence order, so a reversed turn 1 must be visible in the row.  The
    projection also keeps the row JSON-printable — the evidence entries are
    dicts, which Python 3 cannot order, so sorting them raises `TypeError`
    instead of naming the divergence.
    """
    entries = (context or {}).get("evidence") or []
    return [
        {
            "id": entry.get("id"),
            "title": entry.get("title"),
            "heading": entry.get("heading"),
        }
        for entry in entries
        if isinstance(entry, dict)
    ]


def check_context(golden: dict, bench: Path, index: Path, work: Path) -> dict:
    """Compare every context cell against the port's real payload builder.

    The cells run in the committed order, with `none` first.  The `chain` cell
    is the real turn-1 -> turn-2 link: its context is re-derived from the
    port's own `none` record (`contexts.chain_context`), compared with the
    committed one as a named `context.chain` row, and then used for the run —
    so a port whose turn 1 drifted is named instead of being fed a context it
    would never have produced.
    """
    stage = golden["context"]
    document = stage["document"]
    qid, query = document["qid"], document["query"]
    queries_path = work / "queries-context.tsv"
    write_queries(queries_path, [(qid, query)])
    divs: list[dict] = []
    coverage = compare_judge.Coverage()
    cells = stage["cells"]

    def write_cell_context(cell, context_object):
        if context_object is None:
            return None
        path = work / f"context-{cell['name']}.json"
        contexts.write(path, context_object)
        return path

    def dump_job(cell, context_path):
        def run():
            return judge_surface(
                bench,
                index,
                queries_path,
                cell["max_hops"],
                document["config"],
                {qid: query},
                True,
                context=context_path,
            )

        return run

    planned: dict[str, Path | None] = {}
    surfaces: dict[str, dict] = {}
    # `none` is turn 1 of the chain, so it runs first; the rest then run
    # concurrently (independent processes over the same index).
    none_cell = next(cell for cell in cells if cell["name"] == "none")
    planned["none"] = write_cell_context(none_cell, none_cell["context"])
    surfaces["none"] = dump_job(none_cell, planned["none"])()

    lookup = None
    chain_row = None
    jobs = []
    for cell in cells:
        if cell["name"] == "none":
            continue
        context_object = cell["context"]
        if cell["name"] == "chain":
            if lookup is None:
                lookup = contexts.lookup_from_index(index)
            none_record = (surfaces["none"]["queries"]).get(qid)
            if none_record is not None and not none_record.get("error"):
                try:
                    derived = contexts.chain_context(none_record, lookup, query)
                except ValueError as error:
                    raise GoldenError(
                        f"the chain cannot be re-derived from the port's turn 1: {error}"
                    ) from error
                if contexts.serialise(derived) != contexts.serialise(context_object):
                    chain_row = {
                        "item": "context.chain",
                        "family": "context.chain",
                        "query": query,
                        "context": f"{qid} chain",
                        "expected": display(_chain_evidence(context_object)),
                        "actual": display(_chain_evidence(derived)),
                        "detail": (
                            "the port's turn 1 does not reproduce the committed "
                            "chain context"
                        ),
                    }
                # Run the chain with the context this port's own turn 1
                # produces: that is the real multi-turn link.
                context_object = derived
        planned[cell["name"]] = write_cell_context(cell, context_object)
        jobs.append((cell, planned[cell["name"]]))
    for (cell, _), surface in zip(
        jobs, run_all([dump_job(cell, path) for cell, path in jobs])
    ):
        surfaces[cell["name"]] = surface
    if chain_row is not None:
        divs.append(chain_row)

    ran: list[str] = []
    for cell in cells:
        name = cell["name"]
        ran.append(name)
        port_surface = surfaces[name]
        write_surface(work, f"context-{name}.json", port_surface)
        header = {
            "judge": "parity",
            "context": (
                str(planned[name]) if planned[name] is not None else "none"
            ),
            "max_hops": str(cell["max_hops"]),
            **document["config"],
        }
        premises = compare_judge.compare_parameters(port_surface["meta"], header)
        premises += compare_judge.fingerprint_divergences(
            golden["fingerprint"], port_surface["meta"].get("corpus_fingerprint"), "port"
        )
        if premises:
            divs.extend(_label(premises, name))
            continue
        port_record = port_surface["queries"].get(qid)
        if port_record is None:
            divs.append(
                {
                    "item": "context.missing",
                    "family": "context.missing",
                    "query": query,
                    "context": f"{qid} {name}",
                    "expected": "present",
                    "actual": "<missing>",
                }
            )
            continue
        compared, cell_coverage = compare_judge.compare(
            {qid: stage["records"][name]},
            {qid: port_record},
            document["collator"],
        )
        port_side, reference_side = compare_query.split_reference_side(compared)
        divs.extend(_label(port_side, name))
        divs.extend(_label(reference_side, name))
        coverage.merge(cell_coverage)
    if ran != [cell["name"] for cell in cells]:
        raise GoldenError(f"the context cells that ran are {ran}")
    refuse_vacuous("context", coverage.missing())
    return {"divergences": divs, "branches": stage["branches"], "ran": ran}


def _label(divergences: list[dict], name: str) -> list[dict]:
    """Prefix each divergence's context with the cell it came from."""
    for divergence in divergences:
        divergence["context"] = f"{name}: {divergence.get('context', '')}"
    return divergences


def check(golden: dict, cli: Path, bench: Path, work: Path) -> int:
    selectors = golden["selectors"]
    divergences: list[dict] = []
    recorded: list[dict] = []
    lines: list[str] = []

    def emit(line: str) -> None:
        print(line)
        lines.append(line)

    corpus = work / "corpus.jsonl"
    corpus.write_bytes(golden["corpus"])
    index = work / "index.sqlite"
    completed = build_index(cli, corpus, index, selectors["index_workers"])
    if completed.returncode != 0:
        emit(
            "DIVERGENCE build.exit: golden=exit 0 "
            f"port=exit {completed.returncode}: "
            f"{(completed.stderr or completed.stdout).strip()!r}"
        )
        emit("differential-golden: FAIL - the port could not build the golden corpus")
        (work / REPORT).write_text("\n".join(lines) + "\n", encoding="utf-8")
        return EXIT_DIVERGENCE

    # Stage 1: build surface (chunks, statistics, signature, expressions).
    build_queries = list(golden["build"].get("match_query", {}))
    surface = build_surface(cli, index, build_queries)
    write_surface(work, "build.json", surface)
    divergences.extend(compare.compare(golden["build"], surface))

    # Stage 2: query results at every recorded limit.
    texts = dict(golden["queries"])
    result_path = work / "queries.tsv"
    write_queries(result_path, golden["result_queries"])
    query_coverage = compare_query.Coverage()
    for limit in selectors["query_limits"]:
        entry = golden["query"][str(limit)]
        environment = entry["environment"]
        port_surface = query_surface(
            bench,
            index,
            result_path,
            limit,
            selectors["query_max_hops"],
            texts,
        )
        write_surface(work, f"query-{limit}.json", port_surface)
        compared, coverage = compare_query.compare(
            entry["queries"], port_surface["queries"], environment.get("collator")
        )
        parameters = compare_query.compare_parameters(
            port_surface["meta"],
            environment,
            limit,
            selectors["query_max_hops"],
        )
        port_side, reference_side = compare_query.split_reference_side(
            compared + parameters
        )
        divergences.extend(port_side)
        recorded.extend(reference_side)
        query_coverage.merge(coverage)
    refuse_vacuous("query", query_coverage.missing())

    # Stage 3: judge loop for every recorded configuration and hop.  The
    # `defaults` configuration is run without the parameter flags, so the port's
    # own default constants are what the header has to report.
    judge_coverage = compare_judge.Coverage()
    judge_jobs = []
    for record in golden["judge_configs"]:
        judge_path = work / f"queries-{record['name']}.tsv"
        write_queries(judge_path, [(qid, texts[qid]) for qid in record["qids"]])
        for hop in selectors["judge_max_hops"]:
            judge_jobs.append(
                (
                    record,
                    hop,
                    judge_path,
                    lambda record=record, hop=hop, judge_path=judge_path: judge_surface(
                        bench,
                        index,
                        judge_path,
                        hop,
                        record["config"],
                        texts,
                        record["explicit_flags"],
                    ),
                )
            )
    judge_surfaces = run_all([job for *_, job in judge_jobs])
    for (record, hop, _judge_path, _), port_surface in zip(judge_jobs, judge_surfaces):
        entry = record["hops"][str(hop)]
        write_surface(work, f"judge-{record['name']}-{hop}.json", port_surface)
        header = {"judge": "parity", "max_hops": hop, **record["config"]}
        premises = compare_judge.compare_parameters(port_surface["meta"], header)
        premises += compare_judge.fingerprint_divergences(
            golden["fingerprint"], port_surface["meta"].get("corpus_fingerprint"), "port"
        )
        if premises:
            divergences.extend(premises)
            continue
        compared, coverage = compare_judge.compare(
            entry["queries"], port_surface["queries"], entry["environment"].get("collator")
        )
        port_side, reference_side = compare_query.split_reference_side(compared)
        divergences.extend(port_side)
        recorded.extend(reference_side)
        judge_coverage.merge(coverage)
    hops = [int(key) for record in golden["judge_configs"] for key in record["hops"]]
    refuse_vacuous("judge", judge_coverage.missing(exemption_set(set(hops))))

    # Stage 4: the multi-turn context matrix (`plans/context-parity.md` §4).
    context_result = check_context(golden, bench, index, work)
    divergences.extend(context_result["divergences"])

    # Stage 5: the rejection shapes that cannot be part of a buildable corpus.
    divergences.extend(check_rejections(golden, cli, work))

    # Stage 6: the wide record must still exercise the loop's cap boundaries.
    bindings = check_bindings(golden)

    for divergence in recorded:
        emit(divergence_line(divergence, side="REFERENCE-SIDE"))
    for divergence in divergences:
        emit(divergence_line(divergence))

    if divergences:
        verdict = (
            f"differential-golden: FAIL - {len(divergences)} port-side "
            f"divergence(s); {len(recorded)} reference-side record(s)"
        )
        emit(verdict)
        (work / REPORT).write_text("\n".join(lines) + "\n", encoding="utf-8")
        return EXIT_DIVERGENCE
    emit(
        f"differential-golden: OK - build, {len(selectors['query_limits'])} "
        f"query limit(s), {len(golden['judge_configs'])} judge configuration(s) x "
        f"{len(selectors['judge_max_hops'])} hop(s), "
        f"{len(context_result['ran'])} context cell(s), "
        f"{len(golden['rejections']['rows'])} rejection probe(s), "
        f"{BINDING_QID} bindings hop0={bindings['hop0']} "
        f"hop2={bindings['hop2']}->kept {bindings['kept']} final={bindings['final']}; "
        f"{len(recorded)} recorded reference-side item(s)"
    )
    (work / REPORT).write_text("\n".join(lines) + "\n", encoding="utf-8")
    return EXIT_OK


# --------------------------------------------------------------------------
# `--source-golden`: the contentless (`source_dir`) fixture


def source_selectors() -> dict:
    """The run set `source_dir.py --export-golden` writes, mirrored in code."""
    return {
        "limit": EXPECTED_SOURCE_LIMIT,
        "max_hops": EXPECTED_SOURCE_MAX_HOPS,
        "queries": list(EXPECTED_SOURCE_QIDS),
        "probes": [probe[0] for probe in EXPECTED_SOURCE_PROBES],
        "index_workers": EXPECTED_SOURCE_INDEX_WORKERS,
    }


def load_source_golden(root: Path) -> dict:
    """Validate `golden-source/` and return its decoded payloads.

    A missing, extra or corrupt item is a [`GoldenError`] (exit 3), never an
    uncaught traceback.  The manifest's selectors are pinned in code in both
    directions, its digest has to match, the corpus rows have to name committed
    source files with matching digests, and the files on disk must be exactly
    the manifest's list — a stale export is a failure, not ignored.
    """
    manifest = read_json(root / MANIFEST, "manifest")
    if not isinstance(manifest, dict):
        raise GoldenError("the source golden's manifest is not a JSON object")
    if manifest.get("format") != SOURCE_FORMAT:
        raise GoldenError(
            f"the source golden's manifest format is {manifest.get('format')!r}, "
            f"this checker reads {SOURCE_FORMAT}"
        )
    for key in (
        "corpus_fingerprint",
        "corpus_documents",
        "corpus_bytes",
        "chunk_chars",
        "selectors",
        "selectors_sha256",
        "environment",
        "probes",
        "files",
    ):
        if key not in manifest:
            raise GoldenError(f"the source golden's manifest is missing {key!r}")
    selectors = manifest["selectors"]
    problems = selector_differences(selectors, source_selectors())
    if problems:
        raise GoldenError(
            "the source golden's manifest selectors disagree with the expected run set: "
            + "; ".join(problems)
        )
    if manifest["selectors_sha256"] != selectors_digest(selectors):
        raise GoldenError(
            "the source golden's selectors_sha256 does not match its selectors block: "
            f"{manifest['selectors_sha256']} != {selectors_digest(selectors)}"
        )
    if manifest["chunk_chars"] != EXPECTED_SOURCE_CHUNK_CHARS:
        raise GoldenError(
            f"the source golden was built with chunk_chars {manifest['chunk_chars']!r}, "
            f"this checker reads {EXPECTED_SOURCE_CHUNK_CHARS}"
        )

    entries = manifest["files"]
    if not isinstance(entries, list) or not entries:
        raise GoldenError("the source golden's manifest lists no files")
    payloads: dict[str, bytes] = {}
    for entry in entries:
        if not isinstance(entry, dict) or not {"path", "bytes", "sha256"} <= set(entry):
            raise GoldenError(f"a source manifest file entry is malformed: {display(entry)}")
        name = entry["path"]
        if not isinstance(name, str) or Path(name).is_absolute() or ".." in Path(name).parts:
            raise GoldenError(f"a source manifest file path escapes the golden: {name!r}")
        if not isinstance(entry["bytes"], int) or isinstance(entry["bytes"], bool):
            raise GoldenError(
                f"the source manifest byte count for {name} is not an integer: {entry['bytes']!r}"
            )
        require_hex(entry["sha256"], f"sha256 for {name}")
        if name in payloads:
            raise GoldenError(f"the source manifest lists {name} twice")
        path = root / name
        try:
            data = path.read_bytes()
        except FileNotFoundError as error:
            raise GoldenError(f"the source golden is missing the item {name}") from error
        except OSError as error:
            raise GoldenError(f"the source golden item {name} is unreadable: {error}") from error
        if len(data) != entry["bytes"]:
            raise GoldenError(
                f"the source golden item {name} is {len(data)} bytes, the manifest says "
                f"{entry['bytes']}"
            )
        actual = sha256(data)
        if actual != entry["sha256"]:
            raise GoldenError(
                f"the source golden item {name} has sha256 {actual}, the manifest says "
                f"{entry['sha256']}"
            )
        payloads[name] = data

    missing = [name for name in SOURCE_REQUIRED_FILES if name not in payloads]
    if missing:
        raise GoldenError(f"the source golden's manifest does not cover {missing}")
    stray = sorted(
        name
        for name in payloads
        if name not in SOURCE_REQUIRED_FILES and not name.startswith("sources/")
    )
    if stray:
        raise GoldenError(
            f"the source manifest lists files that are not part of the golden: {stray}"
        )
    listed = set(payloads) | {MANIFEST}
    on_disk = {
        path.relative_to(root).as_posix() for path in root.rglob("*") if path.is_file()
    }
    stale = sorted(on_disk - listed)
    if stale:
        raise GoldenError(
            f"the source golden holds {len(stale)} file(s) the manifest does not list: {stale}"
        )
    total = sum(len(data) for data in payloads.values()) + (root / MANIFEST).stat().st_size
    if total > SOURCE_SIZE_LIMIT:
        raise GoldenError(
            f"the source golden is {total} bytes, over the {SOURCE_SIZE_LIMIT}-byte budget"
        )

    corpus = payloads["corpus.jsonl"]
    if sha256(corpus) != manifest["corpus_fingerprint"]:
        raise GoldenError(
            "the source golden's corpus_fingerprint does not match corpus.jsonl: "
            f"{manifest['corpus_fingerprint']} != {sha256(corpus)}"
        )
    if len(corpus) != manifest["corpus_bytes"]:
        raise GoldenError(
            f"corpus.jsonl is {len(corpus)} bytes, the manifest says "
            f"{manifest['corpus_bytes']}"
        )
    rows = parse_corpus(corpus)
    if len(rows) != manifest["corpus_documents"]:
        raise GoldenError(
            f"corpus.jsonl holds {len(rows)} rows, the manifest says "
            f"{manifest['corpus_documents']}"
        )
    sources: dict[str, bytes] = {}
    for name, data in payloads.items():
        if name.startswith("sources/"):
            sources[name[len("sources/") :]] = data
    if not sources:
        raise GoldenError("the source golden carries no source files")
    referenced: set[str] = set()
    for number, row in enumerate(rows):
        path = row.get("path")
        if not isinstance(path, str) or not path:
            raise GoldenError(f"corpus row {number} has no path")
        if path not in sources:
            raise GoldenError(
                f"corpus row {number} names {path!r}, which the golden does not carry "
                "under sources/"
            )
        if sha256(sources[path]) != row.get("sha256"):
            raise GoldenError(
                f"corpus row {number}'s sha256 for {path!r} does not match the "
                "committed source file"
            )
        referenced.add(path)
    orphans = sorted(set(sources) - referenced)
    if orphans:
        raise GoldenError(
            f"the source golden carries sources/ files no corpus row names: {orphans}"
        )

    queries = parse_queries(payloads["queries.tsv"])
    if tuple(qid for qid, _ in queries) != EXPECTED_SOURCE_QIDS:
        raise GoldenError(
            f"queries.tsv holds {[qid for qid, _ in queries]}, expected "
            f"{list(EXPECTED_SOURCE_QIDS)}"
        )
    recorded = manifest["probes"]
    if not isinstance(recorded, list):
        raise GoldenError(f"the source golden's probes are {display(recorded)}")
    actual_probes = tuple(
        (probe.get("name"), probe.get("port"), probe.get("reference"))
        for probe in recorded
        if isinstance(probe, dict)
    )
    if actual_probes != EXPECTED_SOURCE_PROBES:
        raise GoldenError(
            f"the source golden's probes are {actual_probes}, expected "
            f"{EXPECTED_SOURCE_PROBES}"
        )

    environment = manifest["environment"]
    if not isinstance(environment, dict):
        raise GoldenError(f"the source golden's environment is {display(environment)}")
    for key in SOURCE_ENVIRONMENT_KEYS:
        if key not in environment:
            raise GoldenError(f"the source golden's environment is missing {key!r}")
    if environment.get("python") != EXPECTED_PYTHON:
        raise GoldenError(
            f"the source golden was exported under CPython {environment.get('python')!r}, "
            f"this checker pins {EXPECTED_PYTHON!r}"
        )
    if environment.get("unicode") != EXPECTED_UNICODE:
        raise GoldenError(
            f"the source golden was exported under Unicode {environment.get('unicode')!r}, "
            f"this checker pins {EXPECTED_UNICODE!r}"
        )
    reference = environment["reference"]
    if not isinstance(reference, dict) or any(key not in reference for key in SOURCE_REFERENCE_KEYS):
        raise GoldenError(
            "the source golden's environment.reference does not carry "
            f"{list(SOURCE_REFERENCE_KEYS)}"
        )
    for key in SOURCE_REFERENCE_KEYS:
        require_hex(reference[key], f"environment.reference.{key}")

    return {
        "corpus": corpus,
        "corpus_documents": len(rows),
        "sources": sources,
        "queries": queries,
        "build": read_json(root / "reference" / "build.json", "reference build"),
        "read": read_json(root / "reference" / "read.json", "reference read"),
        "probes": recorded,
        "files": {name: len(data) for name, data in payloads.items()},
    }


def source_build_index(bench: Path, corpus: Path, output: Path, tree: Path) -> Path:
    return source_dir.port_build(bench, corpus, output, tree)


def source_build_rows(index: Path) -> dict:
    return source_dir.read_build_surface(index)


def source_read_surface(
    bench: Path, index: Path, queries: Path, tree: Path, texts: dict
) -> dict:
    return source_dir.port_read_surface(bench, index, queries, tree, texts)


def source_copy_fixture(index: Path, tree: Path, target: Path) -> tuple[Path, Path]:
    return source_dir.copy_fixture(index, tree, target)


def source_apply_probe(name: str, db_path: Path, tree: Path) -> dict:
    return source_dir.apply_probe(name, db_path, tree)


def source_freshness(
    bench: Path, index: Path, tree: Path, surface: dict, texts: dict
) -> list[dict]:
    return source_dir.freshness_probe(bench, index, tree, surface, texts)


def join_discriminating_rows(golden: dict) -> list[int]:
    """Chunk ids whose committed body a contiguous `start_char..end_char` slice cannot produce.

    A reader that ignored `spans` and served `text[start_char:end_char]` would
    serve the same bytes for every chunk whose inter-span gaps are all
    `"\\n\\n"`: `source_content`'s join is the contiguous slice there.  Those
    rows cannot tell the two strategies apart, so the fixture must carry at
    least one multi-span chunk whose gap is **not** `"\\n\\n"` and whose
    committed digest therefore differs from the contiguous slice.  An empty
    result means the golden would pass a contiguous slicer.
    """
    paths = {row["document_id"]: row["path"] for row in golden["build"]["source_files"]}
    texts = {
        document_id: golden["sources"][path].decode("utf-8")
        for document_id, path in paths.items()
    }
    digests = {
        chunk["id"]: chunk["content_sha256"]
        for record in golden["read"].values()
        for chunk in record["chunks"]
    }
    found = []
    for chunk in golden["build"]["chunks"]:
        spans = (
            json.loads(chunk["spans"])
            if isinstance(chunk["spans"], str)
            else chunk["spans"]
        )
        if len(spans) < 2:
            continue
        text = texts[chunk["document_id"]]
        gaps = [text[spans[i][1] : spans[i + 1][0]] for i in range(len(spans) - 1)]
        if all(gap == "\n\n" for gap in gaps):
            continue
        contiguous = text[chunk["start_char"] : chunk["end_char"]]
        digest = digests.get(chunk["id"])
        if digest is not None and digest != sha256(contiguous.encode("utf-8")):
            found.append(chunk["id"])
    return found


def check_source(golden: dict, bench: Path, work: Path) -> int:
    """Replay the contentless golden: build rows, read rows and every probe."""
    lines: list[str] = []

    def emit(line: str) -> None:
        print(line)
        lines.append(line)

    corpus = work / "corpus.jsonl"
    corpus.write_bytes(golden["corpus"])
    tree = work / "sources"
    for name, data in golden["sources"].items():
        path = tree / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    queries = work / "queries.tsv"
    write_queries(queries, golden["queries"])
    texts = dict(golden["queries"])

    # Stage 1: the port builds the contentless layout and its rows must equal
    # the reference's (chunks, source_files, counts, statistics, signature).
    index = source_build_index(bench, corpus, work / "port-out", tree)
    build = source_build_rows(index)
    write_surface(work, "source-build.json", build)
    divergences = source_dir.compare_surface(
        {"build": golden["build"]}, {"build": build}, "build"
    )

    # Stage 2: `dump --source-dir` reads the same index; its rows (identity,
    # order, score bits, DOM and body sha256) must equal the reference's.
    read = source_read_surface(bench, index, queries, tree, texts)
    write_surface(work, "source-read.json", read)
    divergences.extend(source_dir.compare_surface(golden["read"], read, "read"))

    # Stage 3: the mutation battery on the port's own build.  Each probe mutates
    # one source/row and the reader must refuse the affected reads.
    ran: list[str] = []
    for probe in golden["probes"]:
        name = probe["name"]
        ran.append(name)
        target = work / "probes" / name
        copied_db, copied_tree = source_copy_fixture(index, tree, target)
        touched = source_apply_probe(name, copied_db, copied_tree)
        surface = source_read_surface(bench, copied_db, queries, copied_tree, texts)
        write_surface(work, f"source-probe-{name}.json", surface)
        errors = sorted(
            {record["error"] for record in surface.values() if record["error"]}
        )
        if probe["port"] not in errors:
            divergences.append(
                {
                    "item": f"probe.{name}.port",
                    "expected": probe["port"],
                    "actual": ", ".join(errors) if errors else "no error",
                }
            )
        mutated_chunk = touched["chunk_id"]
        mutated_document = touched["document_id"]
        served = [
            chunk
            for record in surface.values()
            for chunk in record["chunks"]
            if (mutated_chunk is not None and chunk["id"] == mutated_chunk)
            or (mutated_document is not None and chunk["document_id"] == mutated_document)
        ]
        if mutated_chunk is not None:
            # Only one row's spans moved; the other chunks of its document are
            # legitimately readable.
            served = [chunk for chunk in served if chunk["id"] == mutated_chunk]
        if served:
            divergences.append(
                {
                    "item": f"probe.{name}.served",
                    "expected": "no chunk from the mutated source",
                    "actual": f"{len(served)} chunk(s)",
                }
            )
    # Freshness: two queries in one `dump` process with the file rewritten
    # between them; the second must re-read and report `source_changed`.
    divergences += source_freshness(bench, index, tree, golden["read"], texts)

    if tuple(ran) != tuple(probe[0] for probe in EXPECTED_SOURCE_PROBES):
        raise GoldenError(
            f"the source probes that ran are {ran}, expected "
            f"{[probe[0] for probe in EXPECTED_SOURCE_PROBES]}"
        )

    # A comparison that compared nothing is a golden defect, not agreement.
    coverage = source_dir.read_coverage(golden["read"])
    if not coverage["with_hits"] or not coverage["chunks"]:
        raise GoldenError(f"the committed source read surface is vacuous: {coverage}")
    if coverage["errors"]:
        raise GoldenError(f"the committed source read surface already errors: {coverage}")
    if not any(not record["hop0"] for record in golden["read"].values()):
        raise GoldenError("no committed query returns an empty hop-0 list")
    if not golden["build"].get("chunks"):
        raise GoldenError("the committed build surface holds no chunks rows")
    if not golden["build"].get("source_files"):
        raise GoldenError("the committed build surface holds no source_files rows")
    # A reader that ignored `spans` and sliced `start_char..end_char` must not
    # pass this golden: one committed chunk has a gap that is not `"\n\n"` and a
    # body only the span join produces.
    if not join_discriminating_rows(golden):
        raise GoldenError(
            "the committed source golden holds no multi-span chunk whose gap is "
            'not "\\n\\n" with a body a contiguous start..end slicer cannot produce'
        )

    for divergence in divergences:
        emit(divergence_line(divergence))
    if divergences:
        emit(f"differential-source-golden: FAIL - {len(divergences)} divergence(s)")
        (work / REPORT).write_text("\n".join(lines) + "\n", encoding="utf-8")
        return EXIT_DIVERGENCE
    emit(
        f"differential-source-golden: OK - {len(golden['build']['chunks'])} chunks, "
        f"{len(golden['build']['source_files'])} source_files rows, "
        f"{coverage['queries']} queries ({coverage['chunks']} materialised chunks), "
        f"{len(ran)} mutation probe(s)"
    )
    (work / REPORT).write_text("\n".join(lines) + "\n", encoding="utf-8")
    return EXIT_OK


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--golden", type=Path, default=DEFAULT_GOLDEN)
    parser.add_argument("--cli", type=Path, default=DEFAULT_CLI)
    parser.add_argument("--bench", type=Path, default=DEFAULT_BENCH)
    parser.add_argument(
        "--source-golden",
        action="store_true",
        help=(
            "check the independent contentless (`source_dir`) golden instead: "
            "build with `--source-dir`, compare the build and read rows, and "
            "re-run every mutation probe"
        ),
    )
    parser.add_argument(
        "--source-golden-dir",
        type=Path,
        default=SOURCE_GOLDEN,
        help="the contentless golden tree (default tools/differential/golden-source)",
    )
    parser.add_argument(
        "--work",
        type=Path,
        default=None,
        help="keep the index, the port dumps and report.txt in this directory",
    )
    args = parser.parse_args(argv)

    keep = args.work is not None
    if args.work is None:
        work = Path(tempfile.mkdtemp(prefix="sag2-differential-golden-"))
    else:
        work = args.work
        try:
            work.mkdir(parents=True, exist_ok=True)
        except OSError as error:
            print(f"differential-golden: HARNESS: cannot create {work}: {error}", file=sys.stderr)
            return EXIT_GOLDEN

    label = "differential-source-golden" if args.source_golden else "differential-golden"
    try:
        if args.source_golden:
            if not args.bench.is_file():
                print(
                    f"{label}: sag2-bench is missing at {args.bench}; build it with "
                    "`cargo build --release -p sag2-bench`",
                    file=sys.stderr,
                )
                return EXIT_GOLDEN
            return check_source(load_source_golden(args.source_golden_dir), args.bench, work)
        golden = load_golden(args.golden)
        for path, name in ((args.cli, "sag2-cli"), (args.bench, "sag2-bench")):
            if not path.is_file():
                print(
                    f"{label}: {name} is missing at {path}; build it "
                    f"with `cargo build --release -p {name}`",
                    file=sys.stderr,
                )
                return EXIT_GOLDEN
        return check(golden, args.cli, args.bench, work)
    except GoldenError as error:
        print(f"{label}: GOLDEN: {error}", file=sys.stderr)
        return EXIT_GOLDEN
    except source_dir.HarnessFailure as error:
        print(f"{label}: HARNESS: {error}", file=sys.stderr)
        return EXIT_GOLDEN
    except (judge_port.PortError, query_port.PortError) as error:
        print(f"{label}: DUMP: {error}", file=sys.stderr)
        return EXIT_GOLDEN
    except (
        AttributeError,
        KeyError,
        OSError,
        sqlite3.Error,
        TypeError,
        ValueError,
    ) as error:
        print(
            f"{label}: HARNESS: {type(error).__name__}: {error}",
            file=sys.stderr,
        )
        return EXIT_GOLDEN
    finally:
        if keep:
            print(f"{label}: diagnostics in {work}")
        else:
            import shutil

            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
