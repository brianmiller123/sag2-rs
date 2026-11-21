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

With `--with-queries` it also compares the *query results* against the reference
run in-process with the real `native/sag_rank.c` extension, at `--limit 100`
and `--limit 1`:

* hop-0 ranked chunk ids, document ids and `sag_bm25` scores (bit equality);
* the hop-0 pruning decision (`limit >= 100` only);
* `frequency(term)` per query term;
* `expansion_terms` records (ids/counts/strings exactly, every float by bits;
  `idf` is recomputed by the reference driver);
* `retrieve_expansion`'s per-term restricted lists and the interleaved hits.

The query set includes the empty expression, a single token and a query over
`match_query`'s 80-term cap.  Errors are compared by identity (class + stable
detail), a port error is a divergence, the documented `repair_names` refusal is
anchored to its call path, and the reference's code-point collation stub is
recorded as `query.reference_collation` instead of pretending to evidence UCA
parity.  A run is refused when a content-bearing item only ever compared two
empty sequences.

`--prune-corpus` adds a corpus built to make the pruning branch accept, and
asserts that the reference dump records `accepted` for it.  Both flags default
off: the build-only behaviour and exit codes are unchanged.

With `--with-judge` the run also compares the **judge loop** — pool composition,
`fusion_score`, `ranked()`, the hop-0 protection, the hop-2 split and the DPP
head — by giving both sides the same deterministic judge
(`judge_reference.ParityJudge` and `ParityJudge` in `search_dump.rs`):
`jev_score = (sum(utf8(title + "\n" + content)) % 997) / 997.0`, so every
observable the loop derives from a score is directly diffable.  `--max-hops`
selects the matrix (default `0,1,2`); every hop count runs with the reference's
own default `candidate_k`/`seed_k`/`expansion_term_limit` and with one
non-default set (`7`/`3`/`5`).  The corpus fingerprint is asserted before each
configuration's reference run.  A tied expansion-term difference caused by the
reference's absent `pyuca` is recorded as reference-side
`judge.reference_collation`, as in the query stage, but only when the
reference's terms are the code-point-sorted prefix of the tie run's union (what
the stub must select, including at the `expansion_term_limit` cutoff); any other
substitution stays a port divergence.  `--with-judge` defaults off.

`--with-context` runs the multi-turn matrix of `plans/context-parity.md` §4:
eight context cells plus one real turn-1 -> turn-2 chain on one query.  Each
cell's context is a `search-dump --context` file, handed unchanged to the
reference's `search_sag2(context=...)`.  Both halves run their production
payload builder (the reference's real `JevClient.score`, the port's real
`BatchedJudge`), so the compared `state`/`questions` are the real payload.
`contexts.check_branches` refuses a matrix that stopped exercising a branch.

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
import compare_judge  # noqa: E402
import compare_query  # noqa: E402
import contexts  # noqa: E402
import corpora  # noqa: E402
import judge_port  # noqa: E402
import judge_reference  # noqa: E402
import port  # noqa: E402
import query_port  # noqa: E402
import query_reference  # noqa: E402
import reference  # noqa: E402

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_REFERENCE = REPO_ROOT.parent / "SAG-Benchmark" / "sag2" / "scripts"
DEFAULT_CLI = REPO_ROOT / "target" / "debug" / "sag2-cli"
# The query stage drives `sag2-bench dump`; the build stage keeps using the
# product CLI.
DEFAULT_BENCH = REPO_ROOT / "target" / "debug" / "sag2-bench"
DEFAULT_OUT = REPO_ROOT / "target" / "differential"
DEFAULT_SEEDS = (1, 2, 3, 4, 5)

# The query-result stage (`--with-queries`) runs one hop-0 retrieval and one
# expansion retrieval per query, with `candidate_k = --limit`.  `100` is the
# search default and the smallest limit that reaches the pruning branch; `1` is
# the smallest legal limit, so both ends of the documented `limit` range are
# compared.
QUERY_LIMITS = (100, 1)
QUERY_MAX_HOPS = 1
# The pruning branch runs only at `limit >= 100` (`sag2.py:502`); the prune
# corpus reads this limit's table to assert the decision.  It must stay in
# `QUERY_LIMITS` — `run_prune` checks that instead of keying on a literal.
PRUNING_LIMIT = 100

# The judge stage's matrix (`--with-judge`): every `max_hops` value, each run
# with the reference's own default parameters and with one non-default set.
# The non-default `candidate_k = 7` keeps the final result shorter than the DPP
# cap of ten (so the head slice is the whole result), `seed_k = 3` narrows the
# frontier and `expansion_term_limit = 5` the expansion list.  `None` means
# "read the reference's own defaults" (`judge_reference.defaults`).
DEFAULT_JUDGE_HOPS = (0, 1, 2)
JUDGE_CONFIGS = (
    ("default", None),
    ("narrow", {"candidate_k": 7, "seed_k": 3, "expansion_term_limit": 5}),
)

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


#: The failures `__main__` reports as exit 3: the run could not proceed (a
#: missing side, an unparsable dump, or a reference driver bug).
HARNESS_ERRORS = (
    HarnessError,
    query_port.PortError,
    judge_port.PortError,
    judge_reference.DriverBug,
    contexts.BranchError,
)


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
    query_set: list[str] | None = None,
    bench: Path | None = None,
    judge_hops: tuple[int, ...] | None = None,
    judge_configs: list[tuple[str, dict]] | None = None,
    judge_queries: list[str] | None = None,
    context_stage: bool = False,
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

    if query_set is not None:
        if bench is None:
            raise HarnessError("--with-queries needs the sag2-bench path")
        measured = [
            evaluate_query(
                sag2,
                bench,
                rows,
                corpus_bytes,
                reference_index,
                port_index,
                work,
                query_set,
                limit,
            )
            for limit in QUERY_LIMITS
        ]
        coverage = compare_query.Coverage()
        for entry in measured:
            coverage.merge(compare_query.Coverage.from_dict(entry["coverage"]))
        result["query"] = {
            "environment": measured[0]["environment"],
            "limits": {str(entry["limit"]): entry for entry in measured},
            "divergences": [
                divergence
                for entry in measured
                for divergence in entry["divergences"]
            ],
            "reference_side": [
                divergence
                for entry in measured
                for divergence in entry["reference_side"]
            ],
            "records": {
                str(entry["limit"]): entry["records"] for entry in measured
            },
            "coverage": coverage.as_dict(),
        }
        result["divergences"] = result["divergences"] + result["query"]["divergences"]

    if judge_hops is not None:
        if bench is None:
            raise HarnessError("--with-judge needs the sag2-bench path")
        if judge_queries is None:
            raise HarnessError("--with-judge needs a query set")
        entries = [
            entry
            for max_hops in judge_hops
            for entry in evaluate_judge(
                sag2,
                bench,
                rows,
                corpus_bytes,
                reference_index,
                port_index,
                work,
                judge_queries,
                max_hops,
                judge_configs or [("default", {})],
            )
        ]
        coverage = compare_judge.Coverage()
        for entry in entries:
            coverage.merge(compare_judge.Coverage.from_dict(entry["coverage"]))
        result["judge"] = {
            "entries": {
                f"{entry['max_hops']}@{entry['config']['name']}": entry
                for entry in entries
            },
            "divergences": [
                divergence for entry in entries for divergence in entry["divergences"]
            ],
            "reference_side": [
                divergence
                for entry in entries
                for divergence in entry["reference_side"]
            ],
            "coverage": coverage.as_dict(),
        }
        result["divergences"] = result["divergences"] + result["judge"]["divergences"]

    if context_stage:
        if bench is None:
            raise HarnessError("--with-context needs the sag2-bench path")
        if judge_queries is None:
            raise HarnessError("--with-context needs a query set")
        entry = evaluate_context(
            sag2,
            bench,
            rows,
            corpus_bytes,
            reference_index,
            port_index,
            work,
            judge_queries,
        )
        result["context"] = entry
        result["divergences"] = result["divergences"] + entry["divergences"]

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


def evaluate_query(
    sag2,
    bench: Path,
    rows: list[dict],
    corpus_bytes: bytes,
    reference_index: Path,
    port_index: Path,
    work: Path,
    query_set: list[str],
    limit: int,
) -> dict:
    """Dump both sides' query results at `limit` and compare them item by item.

    The query set is written as `qid<TAB>query` with stable `q<position>` ids,
    so both drivers label rows identically without depending on query text.  The
    port runs first: its `#` header is authoritative for the parameters the
    dump actually used, and `compare_parameters` reports a disagreement with the
    driver's request or the reference's own defaults as a comparison error.
    """
    labelled = [(f"q{position}", query) for position, query in enumerate(query_set)]
    queries_path = work / f"queries-{limit}.tsv"
    queries_path.write_text(
        "".join(f"{qid}\t{query}\n" for qid, query in labelled), encoding="utf-8"
    )
    port_surface = query_port.dump(
        bench,
        port_index,
        queries_path,
        limit,
        QUERY_MAX_HOPS,
        dict(labelled),
    )
    reference_surface = query_reference.dump(
        sag2, rows, corpus_bytes, reference_index, labelled, limit, QUERY_MAX_HOPS
    )
    compared, coverage = compare_query.compare(
        reference_surface["queries"],
        port_surface["queries"],
        reference_surface["environment"]["pyuca"],
    )
    parameters = compare_query.compare_parameters(
        port_surface["meta"], reference_surface["environment"], limit, QUERY_MAX_HOPS
    )
    probe = compare_query.probe_port_error(
        reference_surface["queries"],
        port_surface["queries"],
        reference_surface["environment"]["pyuca"],
    )
    divergences, reference_side = compare_query.split_reference_side(
        compared + parameters
    )
    return {
        "limit": limit,
        "environment": reference_surface["environment"],
        "records": reference_surface["queries"],
        "divergences": divergences,
        "reference_side": reference_side,
        "parameters": port_surface["meta"],
        "probe": probe,
        "coverage": coverage.as_dict(),
    }


def evaluate_judge(
    sag2,
    bench: Path,
    rows: list[dict],
    corpus_bytes: bytes,
    reference_index: Path,
    port_index: Path,
    work: Path,
    query_set: list[str],
    max_hops: int,
    configs: list[tuple[str, dict]],
) -> list[dict]:
    """Dump both sides' judge loop at one `max_hops` and compare every item.

    The corpus-fingerprint premise is asserted before the reference runs: the
    port dump's `# corpus_fingerprint` (read from its index signature) must
    equal the sha256 of the corpus bytes both builds used.  A mismatch is a
    `judge.corpus_fingerprint` divergence and the reference side is not run,
    because two different corpora cannot be compared.  The reference surface
    carries the same fingerprint and is checked the same way.

    The reference index is opened once here and reused for every configuration:
    opening is a signature check, and the retrieval caches it warms are keyed by
    the parameters that differ per configuration.
    """
    expected_fingerprint = sha256(corpus_bytes)
    labelled = [(f"q{position}", query) for position, query in enumerate(query_set)]
    queries_path = work / f"queries-judge-{max_hops}.tsv"
    queries_path.write_text(
        "".join(f"{qid}\t{query}\n" for qid, query in labelled), encoding="utf-8"
    )
    index = sag2.CorpusIndex(
        reference_index, rows, reference.fingerprint(corpus_bytes)
    )
    entries: list[dict] = []
    try:
        for name, config in configs:
            parameters = {"judge": "parity", "max_hops": max_hops, **config}
            port_surface = judge_port.dump(
                bench,
                port_index,
                queries_path,
                max_hops,
                config,
                dict(labelled),
            )
            divergences = compare_judge.compare_parameters(
                port_surface["meta"], parameters
            )
            premises = compare_judge.fingerprint_divergences(
                expected_fingerprint,
                port_surface["meta"].get("corpus_fingerprint"),
                "port",
            )
            entry = {
                "max_hops": max_hops,
                "config": {"name": name, **config},
                "parameters": port_surface["meta"],
                "divergences": [],
                "reference_side": [],
                "coverage": compare_judge.Coverage().as_dict(),
            }
            if premises:
                entry["divergences"] = divergences + premises
                entries.append(entry)
                continue
            reference_surface = judge_reference.dump(
                sag2, index, labelled, config, max_hops
            )
            reference_premises = compare_judge.fingerprint_divergences(
                expected_fingerprint, reference_surface["corpus_fingerprint"], "reference"
            )
            if reference_premises:
                entry["divergences"] = divergences + reference_premises
                entries.append(entry)
                continue
            compared, coverage = compare_judge.compare(
                reference_surface["queries"],
                port_surface["queries"],
                reference_surface["environment"]["collator"],
            )
            port_side, reference_side = compare_query.split_reference_side(
                divergences + compared
            )
            entry["divergences"] = port_side
            entry["reference_side"] = reference_side
            entry["coverage"] = coverage.as_dict()
            entry["environment"] = reference_surface["environment"]
            entries.append(entry)
    finally:
        index.close()
    return entries


def evaluate_context(
    sag2,
    bench: Path,
    rows: list[dict],
    corpus_bytes: bytes,
    reference_index: Path,
    port_index: Path,
    work: Path,
    query_set: list[str],
) -> dict:
    """Run the `plans/context-parity.md` §4 matrix on one corpus.

    One query is selected: the first whose context-free turn reaches hop 2 with
    hop-1 evidence (`contexts.build` raises for one that cannot carry every
    cell).  That turn is the `none` cell *and* the chain's turn 1.  Every other
    cell's context is a JSON file written here and handed to both halves, so
    the reference's `search_sag2(context=...)` and the port's
    `search-dump --context` read the same bytes.

    Both halves run their production payload builder; only the transport is
    replaced.  The corpus-fingerprint premise and the `# context` header are
    asserted per cell, as in the judge stage.
    """
    expected_fingerprint = sha256(corpus_bytes)
    labelled = [(f"q{position}", query) for position, query in enumerate(query_set)]
    lookup = contexts.lookup_from_index(reference_index)
    index = sag2.CorpusIndex(reference_index, rows, reference.fingerprint(corpus_bytes))
    try:
        base_surface = judge_reference.dump(
            sag2, index, labelled[:6], contexts.CONTEXT_CONFIG, 2
        )
        if base_surface["corpus_fingerprint"] != expected_fingerprint:
            raise HarnessError(
                "the reference context turn certifies another corpus: "
                f"{base_surface['corpus_fingerprint']} != {expected_fingerprint}"
            )
        cells = None
        base = None
        reasons: list[str] = []
        for qid, query in labelled[:6]:
            candidate = base_surface["queries"][qid]
            if candidate["error"]:
                reasons.append(f"{qid}: {candidate['error']['class']}")
                continue
            try:
                cells = contexts.build(candidate, lookup, query)
            except ValueError as error:
                reasons.append(str(error))
                continue
            base = candidate
            break
        if cells is None or base is None:
            raise HarnessError(
                "no query in the context set can carry every context cell: "
                + "; ".join(reasons)
            )
        files = contexts.cell_files(work, cells)
        queries_path = work / "queries-context.tsv"
        queries_path.write_text(f"{base['qid']}\t{base['query']}\n", encoding="utf-8")

        entries: list[dict] = []
        records: dict[str, dict] = {}
        coverage = compare_judge.Coverage()
        for cell in cells:
            context_path = files.get(cell["name"])
            parameters = {
                "judge": "parity",
                "context": str(context_path) if context_path else "none",
                "max_hops": str(cell["max_hops"]),
                **contexts.CONTEXT_CONFIG,
            }
            port_surface = judge_port.dump(
                bench,
                port_index,
                queries_path,
                cell["max_hops"],
                contexts.CONTEXT_CONFIG,
                {base["qid"]: base["query"]},
                context=context_path,
            )
            entry = {
                "name": cell["name"],
                "max_hops": cell["max_hops"],
                "parameters": port_surface["meta"],
                "divergences": [],
                "reference_side": [],
            }
            premises = compare_judge.compare_parameters(
                port_surface["meta"], parameters
            )
            premises += compare_judge.fingerprint_divergences(
                expected_fingerprint,
                port_surface["meta"].get("corpus_fingerprint"),
                "port",
            )
            if premises:
                entry["divergences"] = premises
                entries.append(entry)
                continue
            reference_surface = judge_reference.dump(
                sag2,
                index,
                [(base["qid"], base["query"])],
                contexts.CONTEXT_CONFIG,
                cell["max_hops"],
                context=cell["context"],
            )
            reference_premises = compare_judge.fingerprint_divergences(
                expected_fingerprint,
                reference_surface["corpus_fingerprint"],
                "reference",
            )
            if reference_premises:
                entry["divergences"] = premises + reference_premises
                entries.append(entry)
                continue
            compared, cell_coverage = compare_judge.compare(
                reference_surface["queries"],
                port_surface["queries"],
                base_surface["environment"]["collator"],
            )
            port_side, reference_side = compare_query.split_reference_side(
                premises + compared
            )
            entry["divergences"] = port_side
            entry["reference_side"] = reference_side
            coverage.merge(cell_coverage)
            records[cell["name"]] = reference_surface["queries"][base["qid"]]
            entries.append(entry)
        branches = contexts.check_branches(cells, records)
    finally:
        index.close()
    return {
        "qid": base["qid"],
        "query": base["query"],
        "config": dict(contexts.CONTEXT_CONFIG),
        "cells": [
            {
                "name": cell["name"],
                "qid": cell["qid"],
                "max_hops": cell["max_hops"],
                "branch": cell["branch"],
                "context": cell["context"],
            }
            for cell in cells
        ],
        "entries": entries,
        "branches": branches,
        "divergences": [
            divergence for entry in entries for divergence in entry["divergences"]
        ],
        "reference_side": [
            divergence for entry in entries for divergence in entry["reference_side"]
        ],
        "coverage": coverage.as_dict(),
    }


def assert_context_coverage(results: list[dict]) -> None:
    """Refuse a context stage whose compared items never saw content."""
    coverage = compare_judge.Coverage()
    ran = False
    for result in results:
        if "context" not in result:
            continue
        ran = True
        coverage.merge(
            compare_judge.Coverage.from_dict(result["context"]["coverage"])
        )
    if not ran:
        return
    missing = coverage.missing()
    if missing:
        raise HarnessError(
            "context-stage vacuity: these compared items never saw a non-empty "
            "comparison: "
            + ", ".join(
                f"{item} ({count} empty)" for item, count in sorted(missing.items())
            )
        )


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
    sag2,
    cli: Path,
    seed: int,
    root: Path,
    documents: int = corpora.DOCUMENTS_PER_SEED,
    query_set: list[str] | None = None,
    bench: Path | None = None,
    judge_hops: tuple[int, ...] | None = None,
    judge_configs: list[tuple[str, dict]] | None = None,
    judge_queries: list[str] | None = None,
    context_stage: bool = False,
) -> dict:
    rows = corpora.corpus(seed, documents)
    result = evaluate(
        sag2,
        cli,
        rows,
        root,
        corpora.QUERIES,
        query_set,
        bench,
        judge_hops,
        judge_configs,
        judge_queries,
        context_stage,
    )
    for side in ("reference_error", "port_error"):
        if result[side]:
            raise HarnessError(
                f"seed {seed}: the {side.removesuffix('_error')} build failed on the main "
                f"corpus: {result[side]}"
            )
    if "query" in result:
        # The query set contains the documented refusal, so the port-error probe
        # must have run at at least one limit: a run that never exercised the
        # "port error is one divergence" contract is not acceptance evidence.
        # The refusal is limit-dependent (the alias only enters the expansion
        # walk at `--limit 100`), so requiring it at every limit would be wrong.
        # A probe blocked by an already-recorded port error (or a missing port
        # record) has also exercised the refusal clause; that divergence is
        # reported, not swallowed.
        probes = [entry["probe"] for entry in result["query"]["limits"].values()]
        if not any(probe.get("ran") or probe.get("blocked") for probe in probes):
            raise HarnessError(
                f"seed {seed}: the port-error probe did not run at any limit; "
                "the query set must contain the documented reference refusal"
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


def assert_coverage(results: list[dict]) -> None:
    """Refuse a run where a content-bearing item only compared empty surfaces.

    An item may be 0 because both sides produced nothing, which is not
    evidence.  Every content-bearing item must have compared content at least
    once across the run (or be listed in `compare_query.MAY_BE_EMPTY`).

    The early return keys on whether the *query stage ran*, not on whether its
    coverage happens to be empty: a query stage whose every query errored
    identically recorded no comparison, and that is a vacuous run, not an
    absent one.
    """
    coverage = compare_query.Coverage()
    ran = False
    for result in results:
        if "query" in result:
            ran = True
            coverage.merge(
                compare_query.Coverage.from_dict(result["query"]["coverage"])
            )
    if not ran and any(
        "judge" in result or "context" in result for result in results
    ):
        # The query stage did not run and the judge/context stage asserts its
        # own coverage; a build-only run has always refused the empty
        # comparison.
        return
    missing = coverage.missing()
    if missing:
        raise HarnessError(
            "vacuity: these compared items never saw a non-empty comparison: "
            + ", ".join(
                f"{item} ({count} empty)" for item, count in sorted(missing.items())
            )
        )


def assert_judge_coverage(results: list[dict], hops: tuple[int, ...]) -> None:
    """Refuse a judge run where a content-bearing item only compared emptiness.

    The stage's presence is `"judge" in result`; a judge stage that compared
    nothing (every query failed with the same identity on both sides) is
    vacuous, not absent, and is refused.

    The expansion fields are empty on every hop-0 retrieval and hop 0 passes no
    evidence, so a run restricted to `--max-hops 0` exempts them.  The hop-2
    `previous_jev_score` attach exists only when a `max_hops 2` configuration
    reached hop 2, so `judge.evidence.records` is exempt unless one was asked
    for.
    """
    coverage = compare_judge.Coverage()
    ran = False
    for result in results:
        if "judge" not in result:
            continue
        ran = True
        coverage.merge(compare_judge.Coverage.from_dict(result["judge"]["coverage"]))
    if not ran:
        # The judge stage did not run: nothing can be vacuous.
        return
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
    missing = coverage.missing(exempt)
    if missing:
        raise HarnessError(
            "judge-stage vacuity: these compared items never saw a non-empty "
            "comparison: "
            + ", ".join(
                f"{item} ({count} empty)" for item, count in sorted(missing.items())
            )
        )


def run_prune(sag2, cli: Path, bench: Path, root: Path) -> dict:
    """The pruning corpus: one query whose result must come from the branch.

    `match_query` is not re-compared (the corpus exists for the query stage),
    and the run is only meaningful if the reference dump records an *accepted*
    pruning decision — that is the corpus's own assertion.
    """
    rows, query_set = corpora.prune_corpus()
    result = evaluate(sag2, cli, rows, root, [], query_set, bench)
    for side in ("reference_error", "port_error"):
        if result[side]:
            raise HarnessError(
                f"prune corpus: the {side.removesuffix('_error')} build failed: "
                f"{result[side]}"
            )
    if PRUNING_LIMIT not in QUERY_LIMITS:
        raise HarnessError(
            f"QUERY_LIMITS {QUERY_LIMITS} no longer contains the pruning limit "
            f"{PRUNING_LIMIT}; the prune corpus cannot assert the branch"
        )
    decisions = {
        qid: record["pruning"]["decision"] if record["pruning"] else None
        for qid, record in result["query"]["records"][str(PRUNING_LIMIT)].items()
    }
    if "accepted" not in decisions.values():
        raise HarnessError(
            "prune corpus: the pruning branch never accepted "
            f"(decisions: {decisions}); the corpus does not exercise the branch"
        )
    result["seed"] = "prune"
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


def exit_status(total: int) -> int:
    """The process status `main` returns for a divergence count.

    `0` when every compared item agrees; `1` when anything diverged (a
    divergence, a comparison error or a failed build on either side).
    """
    return EXIT_DIVERGENCE if total else 0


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


def query_markdown(results: list[dict]) -> str:
    """The query-result table: one row per item, one column per corpus and limit."""
    columns_by_limit: dict[int, list[tuple[str, list[dict]]]] = {}
    for result in results:
        if "query" not in result:
            continue
        for limit, entry in result["query"]["limits"].items():
            columns_by_limit.setdefault(int(limit), []).append(
                (
                    f"{result['seed']}@{limit}",
                    entry["divergences"] + entry["reference_side"],
                )
            )
    if not columns_by_limit:
        return ""
    blocks = []
    for limit in sorted(columns_by_limit, reverse=True):
        columns = columns_by_limit[limit]
        lines = [
            f"### `--limit {limit}` (hop-0 + one expansion hop)",
            "",
            "| compared item | "
            + " | ".join(f"corpus {label}" for label, _ in columns)
            + " | total |",
            "|---|" + "---|" * (len(columns) + 1),
        ]
        for item in compare_query.TABLE_ITEMS:
            cells = [
                str(compare_query.counts_by_item(divergences).get(item, 0))
                for _, divergences in columns
            ]
            total = sum(int(cell) for cell in cells)
            lines.append(f"| `{item}` | " + " | ".join(cells) + f" | {total} |")
        blocks.append("\n".join(lines))
    return "\n\n".join(blocks) + "\n"


def judge_markdown(results: list[dict]) -> str:
    """The judge-loop table: one row per item, one column per corpus and hop.

    One block per parameter configuration, so the default and non-default runs
    keep separate totals.
    """
    columns_by_config: dict[str, list[tuple[str, list[dict]]]] = {}
    for result in results:
        if "judge" not in result:
            continue
        for entry in result["judge"]["entries"].values():
            columns_by_config.setdefault(entry["config"]["name"], []).append(
                (
                    f"{result['seed']}@{entry['max_hops']}",
                    entry["divergences"] + entry["reference_side"],
                )
            )
    if not columns_by_config:
        return ""
    blocks = []
    for name in sorted(columns_by_config):
        columns = columns_by_config[name]
        lines = [
            f"### judge loop (`--judge parity`, config `{name}`)",
            "",
            "| compared item | "
            + " | ".join(f"corpus {label}" for label, _ in columns)
            + " | total |",
            "|---|" + "---|" * (len(columns) + 1),
        ]
        for item in _markdown_items(columns):
            counts = [
                compare_judge.counts_by_item(divergences) for _, divergences in columns
            ]
            cells = [str(count.get(item, 0)) for count in counts]
            total = sum(int(cell) for cell in cells)
            lines.append(f"| `{item}` | " + " | ".join(cells) + f" | {total} |")
        blocks.append("\n".join(lines))
    return "\n\n".join(blocks) + "\n"


def _markdown_items(columns: list[tuple[str, list[dict]]]) -> list[str]:
    """The declared table items plus any item a record field introduced.

    The comparator names a trace field from the record's own keys, so a new
    field is a real divergence item before it is added to
    `compare_judge.TABLE_ITEMS`; omitting it here would hide the row.
    """
    items = list(compare_judge.TABLE_ITEMS)
    seen = {
        item
        for _, divergences in columns
        for item in compare_judge.counts_by_item(divergences)
    }
    return items + sorted(seen - set(items))


def context_markdown(results: list[dict]) -> str:
    """The context matrix table: one row per compared item, one column per cell."""
    columns = [
        (
            f"{result['seed']}@{entry['name']}",
            entry["divergences"] + entry["reference_side"],
        )
        for result in results
        if "context" in result
        for entry in result["context"]["entries"]
    ]
    if not columns:
        return ""
    lines = [
        "### multi-turn context (`--context`, cells of `plans/context-parity.md`)",
        "",
        "| compared item | "
        + " | ".join(f"cell {label}" for label, _ in columns)
        + " | total |",
        "|---|" + "---|" * (len(columns) + 1),
    ]
    for item in _markdown_items(columns):
        counts = [compare_judge.counts_by_item(divergences) for _, divergences in columns]
        cells = [str(count.get(item, 0)) for count in counts]
        total = sum(int(cell) for cell in cells)
        lines.append(f"| `{item}` | " + " | ".join(cells) + f" | {total} |")
    return "\n".join(lines) + "\n"


def judge_configurations(sag2) -> list[tuple[str, dict]]:
    """The declared matrix, with `None` resolved to the reference's defaults."""
    candidate_k, seed_k, expansion_term_limit = judge_reference.defaults(sag2)
    defaults = {
        "candidate_k": candidate_k,
        "seed_k": seed_k,
        "expansion_term_limit": expansion_term_limit,
    }
    return [
        (name, dict(defaults) if config is None else dict(config))
        for name, config in JUDGE_CONFIGS
    ]


def strip_internal(result: dict) -> dict:
    """The persisted result: everything compared, minus the duplicate surfaces."""
    stripped = {
        key: value for key, value in result.items() if key not in ("rows", "work")
    }
    if "context" in stripped:
        # The cell contexts are inputs, not evidence; the entries and the
        # branch measurements are what a reader needs.
        context = stripped["context"]
        stripped["context"] = {
            "qid": context["qid"],
            "query": context["query"],
            "config": context["config"],
            "cells": [
                {
                    "name": cell["name"],
                    "qid": cell["qid"],
                    "max_hops": cell["max_hops"],
                    "branch": cell["branch"],
                }
                for cell in context["cells"]
            ],
            "entries": context["entries"],
            "branches": context["branches"],
            "divergences": context["divergences"],
            "reference_side": context["reference_side"],
            "coverage": context["coverage"],
        }
    if "query" in stripped:
        # The reference records are the comparison input, not evidence to keep:
        # the divergences, parameters and probe results are what a reader needs.
        query = stripped["query"]
        stripped["query"] = {
            "environment": query["environment"],
            "limits": {
                limit: {
                    "limit": entry["limit"],
                    "parameters": entry["parameters"],
                    "probe": entry["probe"],
                    "divergences": entry["divergences"],
                    "reference_side": entry["reference_side"],
                }
                for limit, entry in query["limits"].items()
            },
            "divergences": query["divergences"],
            "reference_side": query["reference_side"],
            "coverage": query["coverage"],
        }
    return stripped


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--seeds", default=",".join(str(seed) for seed in DEFAULT_SEEDS))
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT)
    parser.add_argument("--reference", type=Path, default=DEFAULT_REFERENCE)
    parser.add_argument("--cli", type=Path, default=DEFAULT_CLI)
    parser.add_argument(
        "--bench",
        type=Path,
        default=DEFAULT_BENCH,
        help=(
            "the `sag2-bench` binary the query and judge stages drive "
            "(`dump`, `search-dump`)"
        ),
    )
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
    parser.add_argument(
        "--with-queries",
        action="store_true",
        help=(
            "also compare the query results (hop-0 ids/order/score bits, the "
            "pruning decision, expansion records and per-term lists); off by "
            "default so the build differential's behaviour is unchanged"
        ),
    )
    parser.add_argument(
        "--prune-corpus",
        action="store_true",
        help=(
            "evaluate the pruning corpus in addition to the seeds; it asserts "
            "that the reference dump records an accepted pruning decision"
        ),
    )
    parser.add_argument(
        "--with-judge",
        action="store_true",
        help=(
            "also compare the judge loop (pool, fusion and judge scores, the "
            "DPP head, every trace field) under the shared deterministic judge; "
            "off by default so the build differential's behaviour is unchanged"
        ),
    )
    parser.add_argument(
        "--with-context",
        action="store_true",
        help=(
            "also compare the multi-turn `context` matrix (eight cells plus one "
            "real turn-1 -> turn-2 chain) with both sides running their real "
            "payload builder; off by default"
        ),
    )
    parser.add_argument(
        "--max-hops",
        default=",".join(str(hop) for hop in DEFAULT_JUDGE_HOPS),
        help=(
            "the judge stage's `max_hops` matrix, comma separated, values 0..=2 "
            "(default 0,1,2); each runs with the default and a non-default "
            "parameter set"
        ),
    )
    parser.add_argument("--keep", action="store_true", help="keep the per-case build directories")
    args = parser.parse_args(argv)

    if not args.cli.is_file():
        raise HarnessError(f"{args.cli} is missing; build it with `cargo build -p sag2-cli`")
    if (
        args.with_queries or args.prune_corpus or args.with_judge or args.with_context
    ) and not args.bench.is_file():
        raise HarnessError(
            f"{args.bench} is missing; build it with `cargo build -p sag2-bench`"
        )
    if not (args.reference / "sag2.py").is_file():
        raise HarnessError(f"{args.reference} does not hold the reference sag2.py")
    judge_hops = tuple(int(value) for value in args.max_hops.split(",") if value.strip())
    if not judge_hops:
        raise HarnessError("--max-hops needs at least one value")
    invalid_hops = [hop for hop in judge_hops if hop not in DEFAULT_JUDGE_HOPS]
    if invalid_hops:
        raise HarnessError(
            f"--max-hops accepts 0, 1 or 2; got {invalid_hops}"
        )
    sag2 = reference.import_reference(args.reference)
    if args.with_queries or args.prune_corpus or args.with_judge or args.with_context:
        sag2 = query_reference.import_query_reference(args.reference)
    judge_configs = judge_configurations(sag2) if args.with_judge else None
    query_set = corpora.QUERY_SET if args.with_queries else None
    judge_queries = (
        corpora.QUERY_SET if (args.with_judge or args.with_context) else None
    )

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
        result = evaluate(
            sag2,
            args.cli,
            rows,
            build_root,
            corpora.QUERIES,
            query_set,
            args.bench,
            judge_hops if args.with_judge else None,
            judge_configs,
            judge_queries,
            args.with_context,
        )
        result["checks"] = {}
        for divergence in result["divergences"]:
            item = table_item(divergence["family"])
            result["checks"][item] = result["checks"].get(item, 0) + 1
        assert_coverage([result])
        if args.with_judge:
            assert_judge_coverage([result], judge_hops)
        if args.with_context:
            assert_context_coverage([result])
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
        result = run_seed(
            sag2,
            args.cli,
            seed,
            build_root,
            args.documents,
            query_set,
            args.bench,
            judge_hops if args.with_judge else None,
            judge_configs,
            judge_queries,
            args.with_context,
        )
        results.append(result)
        (args.out / f"seed-{seed}.json").write_text(
            json.dumps(strip_internal(result), ensure_ascii=False, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )
    seed_results = list(results)

    if args.prune_corpus:
        prune = run_prune(sag2, args.cli, args.bench, build_root)
        results.append(prune)
        (args.out / "prune.json").write_text(
            json.dumps(strip_internal(prune), ensure_ascii=False, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )

    cases = []
    if not args.no_minimize:
        seen_families = set()
        for result in seed_results:
            for divergence in result["divergences"]:
                if divergence["family"] in seen_families:
                    continue
                seen_families.add(divergence["family"])
                # Query- and judge-stage divergences are reported, not shrunk:
                # the minimiser reduces a build corpus against `match_query` and
                # has no query-set label to re-run them with.
                if divergence["family"].startswith(("query.", "judge.")):
                    continue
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

    # Non-vacuity: an item may be 0 because both sides produced nothing, which
    # is not evidence.  Every content-bearing item must have compared content
    # at least once across the run (or be listed in
    # `compare_query.MAY_BE_EMPTY`).
    assert_coverage(results)
    if args.with_judge:
        assert_judge_coverage(results, judge_hops)
    if args.with_context:
        assert_context_coverage(results)

    summary = {
        "seeds": seeds,
        "environment": next(
            (result["environment"] for result in results if "environment" in result), {}
        ),
        "query_environment": next(
            (
                result["query"]["environment"]
                for result in results
                if "query" in result
            ),
            {},
        ),
        "checks": {str(result["seed"]): result["checks"] for result in results},
        "query_checks": {
            f"{result['seed']}@{limit}": compare_query.counts_by_item(
                entry["divergences"] + entry["reference_side"]
            )
            for result in results
            if "query" in result
            for limit, entry in result["query"]["limits"].items()
        },
        "query_probes": {
            f"{result['seed']}@{limit}": entry["probe"]
            for result in results
            if "query" in result
            for limit, entry in result["query"]["limits"].items()
        },
        "query_coverage": {
            str(result["seed"]): result["query"]["coverage"]
            for result in results
            if "query" in result
        },
        "judge_checks": {
            f"{result['seed']}@{key}": compare_judge.counts_by_item(
                entry["divergences"] + entry["reference_side"]
            )
            for result in results
            if "judge" in result
            for key, entry in result["judge"]["entries"].items()
        },
        "judge_coverage": {
            str(result["seed"]): result["judge"]["coverage"]
            for result in results
            if "judge" in result
        },
        "context_checks": {
            f"{result['seed']}@{entry['name']}": compare_judge.counts_by_item(
                entry["divergences"] + entry["reference_side"]
            )
            for result in results
            if "context" in result
            for entry in result["context"]["entries"]
        },
        "context_coverage": {
            str(result["seed"]): result["context"]["coverage"]
            for result in results
            if "context" in result
        },
        "context_branches": {
            str(result["seed"]): result["context"]["branches"]
            for result in results
            if "context" in result
        },
        "divergences": {
            str(result["seed"]): result["divergences"] for result in results
        },
        "statistics_data_text_equal": {
            str(result["seed"]): result["statistics_data_text_equal"]
            for result in seed_results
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
    report = summary_markdown(seed_results, seeds)
    query_report = query_markdown(results)
    if query_report:
        report = f"{report}\n{query_report}"
    judge_report = judge_markdown(results)
    if judge_report:
        report = f"{report}\n{judge_report}"
    context_report = context_markdown(results)
    if context_report:
        report = f"{report}\n{context_report}"
    (args.out / "summary.md").write_text(report, encoding="utf-8")

    total = sum(len(result["divergences"]) for result in results)
    print(summary_markdown(seed_results, seeds))
    if query_report:
        print(query_report)
    if judge_report:
        print(judge_report)
    if context_report:
        print(context_report)
    label = "corpora" if args.prune_corpus else "seeds"
    print(f"divergences: {total} across {len(results)} {label}; repros: {len(cases)}")
    if not args.keep:
        shutil.rmtree(build_root, ignore_errors=True)
    if total:
        print(
            f"differential: {total} divergence(s) across {len(results)} {label}",
            file=sys.stderr,
        )
    return exit_status(total)


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except HARNESS_ERRORS as error:
        print(f"differential: {error}", file=sys.stderr)
        raise SystemExit(3) from error
