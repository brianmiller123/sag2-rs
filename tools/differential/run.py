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
with the exact rerun command and a `case.json` describing the failure; the
recorded expected/actual pair is re-measured on that shipped corpus, not copied
from the seed corpus the divergence was first found in.

Exit codes: `0` every compared item agrees, `1` at least one divergence or a
comparison error (a build that failed on either side), `3` the harness itself
cannot proceed (missing CLI or reference).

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

# `main` returns this when the run compared something and found a difference —
# a divergence or a failed build on either side.  `0` means every compared item
# agrees, so a wrapper can gate on the exit status alone.
EXIT_DIVERGENCE = 1

# The port's documented invalid-corpus rejection (`build.rs`
# `BuildError::EmptyDocument`), printed by `main.rs` with exit code 3.  Any
# other non-zero exit — a panic (101) or a usage error (2) — is a failure, not
# a rejection.
DOCUMENTED_BUILD_REJECTION = "needs non-empty title and text"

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


SAG2_TABLES = (
    "chunks",
    "chunk_fts",
    "metadata",
    "index_statistics",
    "rust_index_metadata",
    "source_files",
)


def inspect_index(path: Path) -> dict:
    """The sag2 tables and chunk rows a build left behind."""
    state = {"tables": [], "chunks": 0}
    if not path.exists():
        return state
    db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    try:
        names = [
            row[0] for row in db.execute("SELECT name FROM sqlite_master WHERE type='table'")
        ]
        state["tables"] = sorted(name for name in names if name in SAG2_TABLES)
        if "chunks" in names:
            state["chunks"] = db.execute("SELECT COUNT(*) FROM chunks").fetchone()[0]
        return state
    finally:
        db.close()


def evaluate_invalid(sag2, cli: Path, rows: list[dict], work: Path, name: str) -> dict:
    """Both builds must reject the corpus on their documented path."""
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

    port_text = None if completed.returncode == 0 else (
        completed.stderr or completed.stdout
    ).strip()
    port_content = inspect_index(port_index)
    reference_content = inspect_index(reference_index)
    return {
        "name": name,
        "reference_error": clean(reference_error),
        "reference_tables": reference_content["tables"],
        "reference_chunks": reference_content["chunks"],
        "port_error": clean(port_text),
        "port_exit": completed.returncode,
        # A panic prints `thread 'main' panicked at ...`; either signal is a crash.
        "port_panic": completed.returncode == port.PANIC_EXIT
        or "panicked at" in (completed.stderr or ""),
        # Both sides open the output path before validating, so a rejection
        # leaves a file behind: the reference writes its whole schema (with
        # zero chunk rows), the port only the empty `metadata` table.  The
        # reference is the behavioural oracle, not the cleanup one; the port's
        # rejection must not reach the insert pass, so no `chunks` table.
        "port_tables": port_content["tables"],
        "port_chunks": port_content["chunks"],
    }


def invalid_divergences(probes: list[dict]) -> list[dict]:
    """Every invalid corpus both sides failed to refuse on the documented path."""
    divergences = []
    for probe in probes:
        item = f"invalid.{probe['name']}"
        reference_rejected = (
            (probe["reference_error"] or "").startswith("ValueError:")
            and probe["reference_chunks"] == 0
        )
        # The port's rejection is exit 3 with `BuildError::EmptyDocument` and
        # no index written.  A panic, a usage error and a corpus that "fails"
        # before the output is even opened are all failures.
        port_rejected = (
            probe["port_exit"] == port.REJECTION_EXIT
            and not probe["port_panic"]
            and DOCUMENTED_BUILD_REJECTION in (probe["port_error"] or "")
            and "chunks" not in probe["port_tables"]
            and probe["port_chunks"] == 0
        )
        if reference_rejected and port_rejected:
            continue
        divergences.append(
            {
                "item": item,
                "family": item,
                "expected": (
                    "documented rejection on both sides (reference ValueError, "
                    f"port exit {port.REJECTION_EXIT} with "
                    f"{DOCUMENTED_BUILD_REJECTION!r}), no chunks table, no rows"
                ),
                "actual": (
                    f"reference: {probe['reference_error'] or 'accept'} "
                    f"(tables: {probe['reference_tables'] or 'none'}, "
                    f"{probe['reference_chunks']} chunks); "
                    f"port: exit {probe['port_exit']}"
                    f"{' panic' if probe['port_panic'] else ''} "
                    f"{(probe['port_error'] or 'accept')!r} "
                    f"(tables: {probe['port_tables'] or 'none'}, "
                    f"{probe['port_chunks']} chunks)"
                ),
            }
        )
    return divergences


def run_seed(
    sag2, cli: Path, seed: int, root: Path, documents: int = corpora.DOCUMENTS_PER_SEED
) -> dict:
    rows = corpora.corpus(seed, documents)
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
        "query": divergence.get("query"),
        "expected": divergence["expected"],
        "actual": divergence["actual"],
        "rows": reduced,
        "budget_calls": 160 - budget[0],
    }


def remeasure(sag2, cli: Path, case: dict, root: Path) -> dict:
    """Re-measure `case`'s family on the minimised corpus it ships.

    `minimize` shrinks the corpus and returns the seed-level pair unchanged, so
    writing that pair next to the reduced corpus would describe documents the
    directory does not contain.  This re-runs the comparison on the shipped
    bytes and records what they measure.
    """
    family = case["family"]
    if family.startswith("invalid."):
        name = family.removeprefix("invalid.")
        divergences = invalid_divergences(
            [evaluate_invalid(sag2, cli, case["rows"], root, name)]
        )
    else:
        queries = [case["query"]] if case["query"] is not None else []
        divergences = evaluate(sag2, cli, case["rows"], root, queries)["divergences"]
    matched = [
        divergence
        for divergence in divergences
        if divergence["family"] == family and divergence.get("query") == case["query"]
    ]
    if not matched:
        raise HarnessError(
            f"seed {case['seed']}: the minimised corpus no longer shows the "
            f"{family!r} divergence, so the repro cannot be recorded"
        )
    return {
        "item": matched[0]["item"],
        "expected": matched[0]["expected"],
        "actual": matched[0]["actual"],
        "measured_divergences": len(divergences),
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
        f"* divergences on this corpus: {case['measured_divergences']}",
        f"* corpus sha256: `{case['corpus_sha256']}`",
        "",
        "`expected` and `actual` below are measured on the shipped",
        "`corpus.jsonl`, not copied from the seed corpus the divergence was",
        "first found in.",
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
    parser.add_argument(
        "--documents",
        type=int,
        default=corpora.DOCUMENTS_PER_SEED,
        help=(
            "documents per seed; above 256 the corpus crosses the prepare "
            "batch both builds use, below it stays in one batch"
        ),
    )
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
        failed = bool(
            result["divergences"] or result["port_error"] or result["reference_error"]
        )
        if not args.keep:
            shutil.rmtree(build_root, ignore_errors=True)
        return EXIT_DIVERGENCE if failed else 0

    seeds = [int(value) for value in args.seeds.split(",") if value.strip()]
    results = []
    for seed in seeds:
        result = run_seed(sag2, args.cli, seed, build_root, args.documents)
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
                        "query": None,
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
        case.update(remeasure(sag2, args.cli, case, build_root))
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
                "measured_divergences": case["measured_divergences"],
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
    if total:
        print(
            f"differential: {total} divergence(s) across {len(results)} seeds",
            file=sys.stderr,
        )
        return EXIT_DIVERGENCE
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except HarnessError as error:
        print(f"differential: {error}", file=sys.stderr)
        raise SystemExit(3) from error
