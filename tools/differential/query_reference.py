"""Reference side of the query-result differential: in-process, real ranking.

The build differential (`reference.py`) stubs `load_rank_extension` because it
never ranks.  This driver ranks, so it loads the **real** `native/sag_rank.c`
extension through `sag2_rank.load_rank_extension` and records its provenance
(path, sha256, compile command, interpreter).

Two interpreter facts are pinned and recorded rather than assumed:

* `pyuca` (the UCA 9.0.0 collator) is a pinned reference dependency that is
  absent here; without it `sag2.py` cannot be imported at all, so the driver
  falls back to the same `Collator` stub `reference.py` installs (it sorts by
  code point).  A term-order divergence caused by that stub is a reference-side
  mechanism, not a port defect.
* the reference targets CPython 3.12, whose `sum()` over floats is Neumaier
  compensated.  On an older interpreter the driver shadows `sag2.sum` with that
  algorithm so the pruning bound is the one the reference implementation
  documents; the mode is recorded.

`QUERY_WORKERS` is set to 1: the dump is a single-threaded observation, and the
worker count only changes how the same per-term lists are scheduled.
"""

from __future__ import annotations

import builtins
import hashlib
import math
import os
import shlex
import sqlite3
import subprocess
import sys
import sysconfig
from pathlib import Path

import reference

# The pruning rewrite `sag2.py:506-509` applies to the ranking SQL.  The trace
# callback sees the statement with its bound parameters inlined, so the
# predicate stops before the first placeholder.
PRUNED_SQL_FRAGMENT = "AND +rowid IN (SELECT rowid FROM chunk_fts WHERE chunk_fts MATCH"
BASE_SQL_FRAGMENT = "WITH top_hits AS MATERIALIZED"

SEED_K = 10
EXPANSION_TERM_LIMIT = 20


def _cpython312_sum(values, start=0):
    """`sum()` with CPython 3.12's compensated float accumulation.

    Non-float streams and a non-zero start use the builtin unchanged: the
    reference only reaches the compensated path for a float generator.
    """
    values = list(values)
    if start != 0 or any(not isinstance(value, float) for value in values):
        return builtins.sum(values, start)
    total = 0.0
    compensation = 0.0
    for value in values:
        next_total = total + value
        if abs(total) >= abs(value):
            compensation += (total - next_total) + value
        else:
            compensation += (value - next_total) + total
        total = next_total
    if compensation != 0.0 and math.isfinite(compensation):
        total += compensation
    return total


def import_query_reference(scripts: Path):
    """Import `sag2` able to rank: real extension, pinned interpreter modes."""
    sag2 = reference.import_reference(scripts)
    if str(scripts) not in sys.path:
        sys.path.insert(0, str(scripts))
    import sag2_rank

    sag2.load_rank_extension = sag2_rank.load_rank_extension
    sag2.QUERY_WORKERS = 1
    if sys.version_info < (3, 12):
        sag2.sum = _cpython312_sum
    return sag2


def _compile_command(source: Path, output: Path) -> list[str]:
    """The command `sag2_rank.extension_path` runs, rebuilt from its source."""
    if sys.platform == "win32":
        return [
            os.environ.get("CC", "cl"),
            "/LD",
            "/O2",
            f"/I{source}",
            str(source / "sag_rank.c"),
            "/link",
            f"/OUT:{output}",
        ]
    compiler = shlex.split(os.environ.get("CC") or sysconfig.get_config_var("CC") or "cc")
    flags = (
        ["-bundle", "-undefined", "dynamic_lookup"]
        if sys.platform == "darwin"
        else ["-shared", "-fPIC"]
    )
    return [
        *compiler,
        "-O3",
        *flags,
        f"-I{source}",
        str(source / "sag_rank.c"),
        "-o",
        str(output),
        "-lm",
    ]


def provenance(sag2, scripts: Path) -> dict:
    """The ranking extension's build inputs and the interpreter pinning."""
    import jieba
    import pyuca
    import regex
    import sag2_rank

    source = scripts / "native"
    ran: list[list[str]] = []
    original = sag2_rank.subprocess.run

    def record(command, *args, **kwargs):
        ran.append([str(part) for part in command])
        return original(command, *args, **kwargs)

    cached_before = sag2_rank.extension_path.cache_info().currsize > 0
    sag2_rank.subprocess.run = record
    try:
        path = sag2_rank.extension_path()
    finally:
        sag2_rank.subprocess.run = original
    command = ran[0] if ran else _compile_command(source, path)
    collator = pyuca.Collator
    return {
        "extension_path": str(path),
        "extension_sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
        "source_sha256": hashlib.sha256((source / "sag_rank.c").read_bytes()).hexdigest(),
        "compile_command": shlex.join(command),
        "compiled_this_run": bool(ran),
        "extension_path_cached": cached_before,
        "python": sys.version.split()[0],
        "sqlite": sqlite3.sqlite_version,
        "regex": regex.__version__,
        "jieba": jieba.__version__,
        "pyuca": (
            "stub(code-point)"
            if getattr(collator, "SAG2_STUB", False)
            else getattr(collator, "UCA_VERSION", "unknown")
        ),
        "sum": "cpython312-compat" if sag2.sum is _cpython312_sum else "native",
        "query_workers": sag2.QUERY_WORKERS,
        "seed_k": SEED_K,
        "expansion_term_limit": EXPANSION_TERM_LIMIT,
    }


def pruning_decision(trace: list[str]) -> str:
    """Derive the branch's outcome from the statements the reference ran.

    The reference executes the restricted statement whenever the branch is
    attempted, and the unrestricted statement only when the acceptance test
    fails.  That is the branch's own control flow, observed rather than
    re-derived.
    """
    attempted = any(PRUNED_SQL_FRAGMENT in sql for sql in trace)
    fell_back = any(
        BASE_SQL_FRAGMENT in sql and PRUNED_SQL_FRAGMENT not in sql for sql in trace
    )
    if not attempted:
        return "not_attempted"
    return "rejected" if fell_back else "accepted"


def _seeds(hits: list[dict]) -> list[dict]:
    """The expansion hop's seeds: the first `SEED_K` hop-0 hits.

    No judge runs, so `jev_score` is the hop-0 fusion score `1/(61+i)`
    (`sag2.py:976`); the port's `dump` uses the same rule.
    """
    return [
        {
            "document_id": hit["document_id"],
            "jev_score": 1.0 / (61.0 + position),
            "content": hit["content"],
        }
        for position, hit in enumerate(hits[:SEED_K])
    ]


def _new_record(qid: str, query: str) -> dict:
    return {
        "qid": qid,
        "query": query,
        "expression": None,
        "expression_error": None,
        "frequency": {},
        "frequency_errors": {},
        "hop0": [],
        "pruning": None,
        "retrieve_error": None,
        "expansion": [],
        "expansion_error": None,
        "terms": [],
        "interleave": [],
    }


def query_record(sag2, index, qid: str, query: str, limit: int, max_hops: int) -> dict:
    record = _new_record(qid, query)
    try:
        expression = index.match_query(query)
    except Exception as error:  # noqa: BLE001 - the reference's own error is the datum
        record["expression_error"] = f"{type(error).__name__}: {error}"
        return record
    record["expression"] = expression

    for term in dict.fromkeys(sag2.tokenize(query)):
        try:
            record["frequency"][term] = index.frequency(term)
        except Exception as error:  # noqa: BLE001
            record["frequency_errors"][term] = f"{type(error).__name__}: {error}"

    trace: list[str] = []
    index.db.set_trace_callback(trace.append)
    try:
        hits = index.retrieve(expression, set(), limit, None)
    except Exception as error:  # noqa: BLE001
        record["retrieve_error"] = f"{type(error).__name__}: {error}"
        return record
    finally:
        index.db.set_trace_callback(None)
    record["pruning"] = {
        "decision": pruning_decision(trace),
        "ids": [hit["id"] for hit in hits],
    }
    record["hop0"] = [
        {
            "rank": rank,
            "chunk_id": hit["id"],
            "document_id": hit["document_id"],
            "score": hit["score"],
        }
        for rank, hit in enumerate(hits)
    ]
    if max_hops == 0:
        return record

    try:
        terms = index.expansion_terms(query, _seeds(hits), EXPANSION_TERM_LIMIT)
    except Exception as error:  # noqa: BLE001
        record["expansion_error"] = f"{type(error).__name__}: {error}"
        return record
    for term in terms:
        frequency = term["document_frequency"]
        record["expansion"].append(
            {
                "term": term["term"],
                "kind": term["kind"],
                "term_frequency": term["term_frequency"],
                "document_frequency": frequency,
                # `sag2.py:643`: recomputed here because the reference returns
                # the scored record without the intermediate factor.
                "idf": math.log(1 + (index.total - frequency + 0.5) / (frequency + 0.5)),
                "query_context_score": term["query_context_score"],
                "unweighted_score": term["unweighted_score"],
                "score": term["score"],
                "seed_weight": term["seed_weight"],
                "seed_jev_score": term["seed_jev_score"],
                "seed_document_id": term["seed_document_id"],
                "name": term.get("name"),
            }
        )

    seen = {hit["id"] for hit in hits}
    try:
        expansion_hits, queries = index.retrieve_expansion(expression, terms, seen, limit)
    except Exception as error:  # noqa: BLE001
        record["expansion_error"] = f"{type(error).__name__}: {error}"
        return record
    for item in queries:
        # The per-term restricted ranking is the list `retrieve_expansion`
        # interleaved from.  Re-asking with the query's own resolved term and
        # ranking expression is the same cache key, so it reads that ranking.
        try:
            rows = index.retrieve(
                item["ranking_expression"], seen, limit, item["term"]
            )
            row_records = [
                {
                    "rank": rank,
                    "chunk_id": row["id"],
                    "document_id": row["document_id"],
                    "score": row["score"],
                }
                for rank, row in enumerate(rows)
            ]
            error = None
        except Exception as failure:  # noqa: BLE001
            row_records = []
            error = f"{type(failure).__name__}: {failure}"
        record["terms"].append(
            {
                "term_rank": item["term_rank"],
                "term": item["term"],
                "kind": item["kind"],
                "match_expression": item["match_expression"],
                "ranking_expression": item["ranking_expression"],
                "retrieved_count": item["retrieved_count"],
                "rows": row_records,
                "error": error,
            }
        )
    record["interleave"] = [
        {
            "rank": rank,
            "chunk_id": hit["id"],
            "document_id": hit["document_id"],
            "score": hit["score"],
            "expansion_term": hit["expansion_term"],
            "expansion_term_rank": hit["expansion_term_rank"],
            "expansion_bm25_rank": hit["expansion_bm25_rank"],
        }
        for rank, hit in enumerate(expansion_hits)
    ]
    return record


def dump(
    sag2,
    rows: list[dict],
    corpus_bytes: bytes,
    db_path: Path,
    queries: list[tuple[str, str]],
    limit: int,
    max_hops: int,
) -> dict:
    """Open the reference index and dump the query surface.

    The returned surface is `{"environment": <provenance>, "queries": {...}}`.
    The environment block is the dump header: it names the extension path, its
    sha256, the `sag_rank.c` sha256 and the compile command, plus the
    interpreter facts (Python, SQLite, `regex`, `jieba`, the pyuca stub state,
    the `sum` mode and the worker count) that decide how the reference ranked.

    The pruning decision is read from the statements the reference executed, so
    each expression must be retrieved once per index: a second retrieval of the
    same `(expression, excluded, limit, term)` key is served from the
    reference's cache and runs neither statement.  The harness's query sets have
    distinct expressions per corpus; a future set with a repeated expression
    must deduplicate it or the decision would read `not_attempted`.
    """
    index = sag2.CorpusIndex(db_path, rows, reference.fingerprint(corpus_bytes))
    try:
        return {
            "environment": provenance(sag2, Path(sag2.__file__).parent),
            "queries": {
                qid: query_record(sag2, index, qid, query, limit, max_hops)
                for qid, query in queries
            },
        }
    finally:
        index.close()
