#!/usr/bin/env python3
"""Seeded differential harness: `sag2-cli` (Rust) against `sag2.py` (Python).

For each seed this generates an adversarial corpus, builds it on both sides,
and compares every semantic row the plan names:

* every `chunks` row (`id`, `document_id`, `source_id`, `heading`, `content`,
  `spans`, plus the Gate D columns `title`, `full_doc`, `characters`), and the
  row count;
* the `documents` (distinct `document_id`) and `freq_keys` counts;
* every key of `index_statistics.data`, `diversity_idf` as raw `f64` bits;
* `metadata.signature`;
* `CorpusIndex.match_query` bytes for the fixed query set (including `"`,
  `NEAR`, `*`, CJK, combining marks and mixed case).

Divergences are shrunk to a minimal corpus, written under `<out>/repro/<n>/`
with the exact rerun command and a `case.json` describing the failure.

The reference needs `sag2.py`, `chunking.py` and `sag2_rank.py`; `pyuca` and
`tiktoken` are stubbed because nothing compared here uses them.  Run with
`--corpus <file>` to re-evaluate one corpus (that is what a repro dir points
at).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

if os.environ.get("PYTHONHASHSEED") != "0":
    # `_load_statistics` builds `diversity_idf` from a `set`-derived stream;
    # a fixed seed keeps the reference dump byte-stable across runs.
    os.execve(sys.executable, [sys.executable, *sys.argv], {**os.environ, "PYTHONHASHSEED": "0"})

import compare  # noqa: E402  - local module
import corpora  # noqa: E402
import port  # noqa: E402
import reference  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_REFERENCE = REPO_ROOT.parent / "SAG-Benchmark" / "sag2" / "scripts"
DEFAULT_CLI = REPO_ROOT / "target" / "debug" / "sag2-cli"
DEFAULT_OUT = REPO_ROOT / "target" / "differential"
DEFAULT_SEEDS = (1, 2, 3, 4, 5)

TABLE_ITEMS = (
    "chunks.row_count",
    "chunks.id",
    "chunks.document_id",
    "chunks.source_id",
    "chunks.heading",
    "chunks.content",
    "chunks.spans",
    "chunks.title",
    "chunks.full_doc",
    "chunks.characters",
    "documents.count",
    "freq_keys",
    "statistics.total",
    "statistics.document_count",
    "statistics.frequencies",
    "statistics.title_phrases",
    "statistics.aliases",
    "statistics.diversity_idf",
    "statistics.source_statistics_complete",
    "metadata.signature",
)

MAP_PREFIXES = (
    "statistics.diversity_idf[",
    "statistics.frequencies[",
    "statistics.aliases[",
)


class HarnessError(RuntimeError):
    """The harness itself cannot proceed (missing CLI, reference build fails)."""


def table_item(family: str) -> str:
    for prefix in MAP_PREFIXES:
        if family.startswith(prefix):
            return prefix.rstrip("[")
    return family


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def environment(sag2, cli: Path, reference_db: Path, port_db: Path) -> dict:
    import jieba
    import regex
    import unicodedata

    def sqlite_version(path: Path) -> str:
        db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
        try:
            return db.execute("SELECT sqlite_version()").fetchone()[0]
        finally:
            db.close()

    return {
        "reference_python": sys.version.split()[0],
        "reference_unicodedata": unicodedata.unidata_version,
        "reference_regex": regex.__version__,
        "reference_jieba": jieba.__version__,
        "reference_sqlite": sqlite_version(reference_db),
        "port_sqlite": sqlite_version(port_db),
        "port_cli_sha256": sha256(cli.read_bytes()),
    }


def evaluate(
    sag2,
    cli: Path,
    rows: list[dict],
    root: Path,
    queries: list[str],
) -> dict:
    """Build `rows` on both sides in a fresh directory and compare them."""
    work = Path(tempfile.mkdtemp(dir=root, prefix="case-"))
    corpus_path = work / "corpus.jsonl"
    corpus_bytes = corpora.write(corpus_path, rows)
    port_index = work / "port.sqlite"
    reference_index = work / "reference.sqlite"

    completed = port.run_build(cli, corpus_path, port_index)
    port_error = None if completed.returncode == 0 else (
        f"{completed.returncode}: {(completed.stderr or completed.stdout).strip()}"
    )
    reference_surface, reference_error = reference.build(
        sag2, rows, corpus_bytes, reference_index, queries
    )
    result = {
        "corpus_sha256": sha256(corpus_bytes),
        "documents": len(rows),
        "port_error": port_error,
        "reference_error": reference_error,
        "divergences": [],
        "match_query": {},
        "statistics_data_text_equal": None,
        "work": str(work),
    }
    if port_error or reference_error:
        return result
    port_surface = port.dump(cli, port_index, queries)
    result["match_query"] = {
        query: {
            "reference": reference_surface["match_query"][query],
            "port": port_surface["match_query"][query],
        }
        for query in queries
    }
    result["divergences"] = compare.compare(reference_surface, port_surface)

    def canonical(raw: str) -> str:
        return json.dumps(json.loads(raw), ensure_ascii=False, sort_keys=True, separators=(",", ":"))

    # Object key order is not part of the row's meaning: the reference emits
    # `aliases`/`diversity_idf` in corpus/set order, the port sorts them.  The
    # semantic comparison above uses the parsed maps; this flag records that the
    # only raw-text difference is that order.
    result["statistics_data_text_equal"] = (
        reference_surface["statistics"]["raw"] == port_surface["statistics"]["raw"]
    )
    result["statistics_data_values_equal"] = canonical(
        reference_surface["statistics"]["raw"]
    ) == canonical(port_surface["statistics"]["raw"])
    result["chunks"] = len(port_surface["chunks"])
    result["environment"] = environment(sag2, cli, reference_index, port_index)
    return result


def chunk_count(path: Path) -> int:
    if not path.exists():
        return 0
    db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    try:
        present = db.execute(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='chunks')"
        ).fetchone()[0]
        return db.execute("SELECT COUNT(*) FROM chunks").fetchone()[0] if present else 0
    finally:
        db.close()


def evaluate_invalid(sag2, cli: Path, rows: list[dict], work: Path, name: str) -> dict:
    """Both builds must reject the corpus and commit no chunk rows."""
    corpus_path = work / f"invalid-{name}.jsonl"
    corpus_bytes = corpora.write(corpus_path, rows)
    port_index = work / f"invalid-{name}-port.sqlite"
    reference_index = work / f"invalid-{name}-reference.sqlite"
    completed = port.run_build(cli, corpus_path, port_index)
    reference_surface, reference_error = reference.build(
        sag2, rows, corpus_bytes, reference_index, []
    )
    del reference_surface

    def clean(message):
        return None if message is None else message.replace(str(work), "<work>")

    return {
        "name": name,
        "reference_error": clean(reference_error),
        "port_error": clean(
            None
            if completed.returncode == 0
            else f"{completed.returncode}: {(completed.stderr or completed.stdout).strip()}"
        ),
        "reference_chunks": chunk_count(reference_index),
        "port_chunks": chunk_count(port_index),
    }


def invalid_divergences(probes: list[dict]) -> list[dict]:
    divergences = []
    for probe in probes:
        item = f"invalid.{probe['name']}"
        expected = "reject, 0 chunks"
        actual = (
            f"{'reject' if probe['reference_error'] else 'accept'} "
            f"({probe['reference_chunks']} chunks), "
            f"{'reject' if probe['port_error'] else 'accept'} "
            f"({probe['port_chunks']} chunks)"
        )
        if probe["reference_error"] and probe["port_error"]:
            if probe["reference_chunks"] == 0 and probe["port_chunks"] == 0:
                continue
        divergences.append(
            {
                "item": item,
                "family": item,
                "expected": expected,
                "actual": actual,
            }
        )
    return divergences


def run_seed(sag2, cli: Path, seed: int, root: Path) -> dict:
    rows = corpora.corpus(seed)
    result = evaluate(sag2, cli, rows, root, corpora.QUERIES)
    for side in ("reference_error", "port_error"):
        if result[side]:
            raise HarnessError(
                f"seed {seed}: the {side.removesuffix('_error')} build failed on the main "
                f"corpus: {result[side]}"
            )
    work = Path(result["work"])
    probes = [
        evaluate_invalid(sag2, cli, invalid_rows, work, name)
        for name, invalid_rows in corpora.invalid_corpora().items()
    ]
    result["invalid"] = probes
    result["invalid_divergences"] = invalid_divergences(probes)
    result["divergences"] = result["divergences"] + result["invalid_divergences"]
    result["seed"] = seed
    result["rows"] = rows
    result["checks"] = {}
    for divergence in result["divergences"]:
        item = table_item(divergence["family"])
        result["checks"][item] = result["checks"].get(item, 0) + 1
    return result


def predicate_for(family: str, queries: list[str]):
    def predicate(candidate_rows: list[dict], sag2, cli: Path, root: Path) -> bool:
        result = evaluate(sag2, cli, candidate_rows, root, queries)
        return any(divergence["family"] == family for divergence in result["divergences"])

    return predicate


def ddmin(items: list[dict], predicate, budget: list[int]) -> list[dict]:
    """Greedy subset minimisation: keep the smallest half that still fails."""
    n = 2
    while len(items) >= 2 and budget[0] > 0:
        size = math.ceil(len(items) / n)
        parts = [items[start : start + size] for start in range(0, len(items), size)]
        reduced = False
        for part in parts:
            if not part or budget[0] <= 0:
                continue
            budget[0] -= 1
            if predicate(part):
                items, n, reduced = part, max(2, n - 1), True
                break
        if not reduced:
            if n >= len(items):
                break
            n = min(n * 2, len(items))
    return items


def shrink_field(rows: list[dict], field: str, predicate, budget: list[int]) -> list[dict]:
    """Shrink one string field of a single-row corpus by halving."""
    value = rows[0].get(field, "")
    n = 2
    while len(value) >= 2 and budget[0] > 0:
        size = math.ceil(len(value) / n)
        parts = [value[start : start + size] for start in range(0, len(value), size)]
        reduced = False
        for part in parts:
            if budget[0] <= 0:
                break
            candidate = [dict(rows[0])]
            candidate[0][field] = part
            budget[0] -= 1
            if predicate(candidate):
                value, n, reduced = part, max(2, n - 1), True
                break
        if not reduced:
            if n >= len(value):
                break
            n = min(n * 2, len(value))
    row = dict(rows[0])
    row[field] = value
    return [row]


def minimize(sag2, cli: Path, seed: int, rows: list[dict], divergence: dict, root: Path) -> dict:
    family = divergence["family"]
    queries = [divergence["query"]] if "query" in divergence else []
    predicate = predicate_for(family, queries)
    budget = [160]

    def holds(candidate_rows):
        return predicate(candidate_rows, sag2, cli, root)

    reduced = ddmin([dict(row) for row in rows], holds, budget)
    if len(reduced) == 1 and family.startswith(("chunks.", "statistics.diversity_idf[", "statistics.frequencies[")):
        for field in ("text", "title"):
            reduced = shrink_field(reduced, field, holds, budget)
    return {
        "seed": seed,
        "family": family,
        "item": divergence["item"],
        "expected": divergence["expected"],
        "actual": divergence["actual"],
        "rows": reduced,
        "budget_calls": 160 - budget[0],
    }


def write_repro(directory: Path, case: dict) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    documents = len(case["rows"])
    corpus_bytes = corpora.write(directory / "corpus.jsonl", case["rows"])
    case = {key: value for key, value in case.items() if key != "rows"}
    case["corpus_sha256"] = sha256(corpus_bytes)
    case["documents"] = documents
    case["rerun"] = (
        f"python3 tools/differential/run.py --corpus {directory / 'corpus.jsonl'} "
        f"--out {directory / 'rerun'}"
    )
    (directory / "case.json").write_text(
        json.dumps(case, ensure_ascii=False, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    lines = [
        f"# Repro: {case['item']}",
        "",
        f"* seed: {case['seed']}",
        f"* divergence family: `{case['family']}`",
        f"* documents: {case['documents']} (minimised from {case['seed']}'s corpus)",
        f"* corpus sha256: `{case['corpus_sha256']}`",
        "",
        "Reference:",
        "",
        "```",
        case["expected"],
        "```",
        "",
        "Port:",
        "",
        "```",
        case["actual"],
        "```",
        "",
        "Rerun:",
        "",
        "```sh",
        case["rerun"],
        "```",
        "",
    ]
    (directory / "README.md").write_text("\n".join(lines), encoding="utf-8")


def summary_markdown(results: list[dict], seeds: list[int]) -> str:
    items = list(TABLE_ITEMS)
    for query in corpora.QUERIES:
        items.append(f"match_query[{query!r}]")
    for name in corpora.invalid_corpora():
        items.append(f"invalid.{name}")
    lines = [
        "| compared item | " + " | ".join(f"seed {seed}" for seed in seeds) + " | total |",
        "|---|" + "---|" * len(seeds) + "---|",
    ]
    for item in items:
        cells = [str(result["checks"].get(item, 0)) for result in results]
        total = sum(int(cell) for cell in cells)
        lines.append(f"| `{item}` | " + " | ".join(cells) + f" | {total} |")
    lines.append("")
    lines.append(
        "| seed | documents | chunks | divergences | statistics.data values equal "
        "(canonical JSON) | raw text equal |"
    )
    lines.append("|---|---|---|---|---|---|")
    for result in results:
        lines.append(
            f"| {result['seed']} | {result['documents']} | {result['chunks']} | "
            f"{len(result['divergences'])} | {result['statistics_data_values_equal']} | "
            f"{result['statistics_data_text_equal']} |"
        )
    return "\n".join(lines) + "\n"


def strip_internal(result: dict) -> dict:
    """The persisted result: everything compared, minus the duplicate surfaces."""
    return {
        key: value for key, value in result.items() if key not in ("rows", "work")
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--seeds", default=",".join(str(seed) for seed in DEFAULT_SEEDS))
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT)
    parser.add_argument("--reference", type=Path, default=DEFAULT_REFERENCE)
    parser.add_argument("--cli", type=Path, default=DEFAULT_CLI)
    parser.add_argument("--corpus", type=Path, help="evaluate one corpus JSONL instead of the seeds")
    parser.add_argument("--no-minimize", action="store_true")
    parser.add_argument("--keep", action="store_true", help="keep the per-case build directories")
    args = parser.parse_args(argv)

    if not args.cli.is_file():
        raise HarnessError(f"{args.cli} is missing; build it with `cargo build -p sag2-cli`")
    if not (args.reference / "sag2.py").is_file():
        raise HarnessError(f"{args.reference} does not hold the reference sag2.py")
    sag2 = reference.import_reference(args.reference)

    args.out.mkdir(parents=True, exist_ok=True)
    build_root = Path(tempfile.mkdtemp(dir=args.out, prefix="builds-"))
    repro_root = args.out / "repro"
    if repro_root.exists():
        shutil.rmtree(repro_root)

    if args.corpus:
        rows = [
            json.loads(line)
            for line in args.corpus.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        result = evaluate(sag2, args.cli, rows, build_root, corpora.QUERIES)
        result["checks"] = {}
        for divergence in result["divergences"]:
            item = table_item(divergence["family"])
            result["checks"][item] = result["checks"].get(item, 0) + 1
        (args.out / "corpus-result.json").write_text(
            json.dumps(strip_internal(result), ensure_ascii=False, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )
        print(json.dumps(result["divergences"], ensure_ascii=False, indent=2))
        if not args.keep:
            shutil.rmtree(build_root, ignore_errors=True)
        return 0

    seeds = [int(value) for value in args.seeds.split(",") if value.strip()]
    results = []
    for seed in seeds:
        result = run_seed(sag2, args.cli, seed, build_root)
        results.append(result)
        (args.out / f"seed-{seed}.json").write_text(
            json.dumps(strip_internal(result), ensure_ascii=False, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )

    cases = []
    if not args.no_minimize:
        seen_families = set()
        for result in results:
            for divergence in result["divergences"]:
                if divergence["family"] in seen_families:
                    continue
                seen_families.add(divergence["family"])
                if divergence["family"].startswith("invalid."):
                    name = divergence["family"].removeprefix("invalid.")
                    case = {
                        "seed": result["seed"],
                        "family": divergence["family"],
                        "item": divergence["item"],
                        "expected": divergence["expected"],
                        "actual": divergence["actual"],
                        "rows": corpora.invalid_corpora()[name],
                        "budget_calls": 0,
                    }
                else:
                    case = minimize(
                        sag2,
                        args.cli,
                        result["seed"],
                        result["rows"],
                        divergence,
                        build_root,
                    )
                cases.append(case)

    for position, case in enumerate(cases, start=1):
        write_repro(repro_root / f"{position:02d}", case)

    summary = {
        "seeds": seeds,
        "environment": next(
            (result["environment"] for result in results if "environment" in result), {}
        ),
        "checks": {str(result["seed"]): result["checks"] for result in results},
        "divergences": {
            str(result["seed"]): result["divergences"] for result in results
        },
        "statistics_data_text_equal": {
            str(result["seed"]): result["statistics_data_text_equal"] for result in results
        },
        "repros": [
            {
                "index": position,
                "seed": case["seed"],
                "family": case["family"],
                "documents": len(case["rows"]),
            }
            for position, case in enumerate(cases, start=1)
        ],
    }
    (args.out / "summary.json").write_text(
        json.dumps(summary, ensure_ascii=False, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    (args.out / "summary.md").write_text(summary_markdown(results, seeds), encoding="utf-8")

    total = sum(len(result["divergences"]) for result in results)
    print(summary_markdown(results, seeds))
    print(f"divergences: {total} across {len(results)} seeds; repros: {len(cases)}")
    if not args.keep:
        shutil.rmtree(build_root, ignore_errors=True)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except HarnessError as error:
        print(f"differential: {error}", file=sys.stderr)
        raise SystemExit(3) from error
