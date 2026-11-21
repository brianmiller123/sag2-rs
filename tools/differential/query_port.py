"""Port side of the query-result differential: drive `sag2-bench dump`.

The dump is a development surface (`crates/sag2-bench/src/dump.rs`); parsing it
back into the same record shape `query_reference` produces lets the comparator
work on values, not on two text formats.  Floats were written with Rust's `{:?}`
(shortest round-trip), so `float()` recovers the exact bits.
"""

from __future__ import annotations

import subprocess
from pathlib import Path

# `sag2-bench` exit codes (`main.rs`): 0 success, 2 usage error, 3 runtime.
PANIC_EXIT = 101


class PortError(RuntimeError):
    """The port dump failed; the harness cannot compare anything."""


def unescape(text: str) -> str:
    out: list[str] = []
    index = 0
    while index < len(text):
        character = text[index]
        if character != "\\":
            out.append(character)
            index += 1
            continue
        following = text[index + 1] if index + 1 < len(text) else ""
        if following == "t":
            out.append("\t")
        elif following == "n":
            out.append("\n")
        elif following == "r":
            out.append("\r")
        elif following == "\\":
            out.append("\\")
        else:
            out.append("\\")
            out.append(following)
        index += 2
    return "".join(out)


def dump(
    bench: Path,
    index: Path,
    queries: Path,
    limit: int,
    max_hops: int,
    query_text: dict[str, str] | None = None,
) -> dict:
    completed = subprocess.run(
        [
            str(bench),
            "dump",
            "--index",
            str(index),
            "--queries",
            str(queries),
            "--limit",
            str(limit),
            "--max-hops",
            str(max_hops),
        ],
        capture_output=True,
        text=True,
    )
    if completed.returncode != 0:
        raise PortError(
            f"sag2-bench dump exited {completed.returncode}: "
            f"{(completed.stderr or completed.stdout).strip()}"
        )
    return parse(completed.stdout, query_text)


def _record(qid: str, query: str) -> dict:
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


def parse(text: str, queries: dict[str, str] | None = None) -> dict:
    """Parse the dump TSV into `{qid: record}` (the reference record shape)."""
    records: dict[str, dict] = {}
    queries = queries or {}
    for line in text.splitlines():
        if not line or line.startswith("#"):
            continue
        fields = [unescape(field) for field in line.split("\t")]
        if len(fields) < 2:
            raise PortError(f"dump row has no item column: {line!r}")
        qid, item, payload = fields[0], fields[1], fields[2:]
        record = records.setdefault(qid, _record(qid, queries.get(qid, "")))
        try:
            apply(record, item, payload)
        except (IndexError, ValueError) as error:
            raise PortError(f"dump row malformed ({item}): {line!r}: {error}") from error
    return records


def apply(record: dict, item: str, payload: list[str]) -> None:
    if item == "expression":
        record["expression"] = payload[0]
    elif item == "expression.error":
        record["expression_error"] = payload[0]
    elif item == "frequency":
        record["frequency"][payload[0]] = int(payload[1])
    elif item == "frequency.error":
        if len(payload) == 2:
            record["frequency_errors"][payload[0]] = payload[1]
        else:
            record["frequency_errors"]["*"] = payload[0]
    elif item == "hop0":
        record["hop0"].append(
            {
                "rank": int(payload[0]),
                "chunk_id": int(payload[1]),
                "document_id": int(payload[2]),
                "score": float(payload[3]),
            }
        )
    elif item == "pruning":
        ids = [int(value) for value in payload[1].split(",") if value]
        record["pruning"] = {"decision": payload[0], "ids": ids}
    elif item == "retrieve.error":
        record["retrieve_error"] = payload[0]
    elif item == "expansion.counts":
        record["expansion"].append(
            {
                "term_rank": int(payload[0]),
                "term": payload[1],
                "kind": payload[2],
                "term_frequency": int(payload[3]),
                "document_frequency": int(payload[4]),
                "seed_document_id": int(payload[5]),
                "name": None if payload[6] == "-" else payload[6],
            }
        )
    elif item == "expansion.floats":
        # `expansion.counts` precedes its float row; merge by term rank.
        rank = int(payload[0])
        target = next(
            (entry for entry in record["expansion"] if entry["term_rank"] == rank), None
        )
        if target is None:
            raise PortError(f"expansion.floats without counts for rank {rank}")
        target.update(
            {
                "idf": float(payload[2]),
                "query_context_score": float(payload[3]),
                "unweighted_score": float(payload[4]),
                "score": float(payload[5]),
                "seed_weight": float(payload[6]),
                "seed_jev_score": float(payload[7]),
            }
        )
    elif item == "expansion.error":
        record["expansion_error"] = payload[0]
    elif item == "term.meta":
        record["terms"].append(
            {
                "term_rank": int(payload[0]),
                "term": payload[1],
                "kind": payload[2],
                "match_expression": payload[3],
                "ranking_expression": payload[4],
                "retrieved_count": int(payload[5]),
                "rows": [],
                "error": None,
            }
        )
    elif item == "term":
        target = next(
            (entry for entry in record["terms"] if entry["term_rank"] == int(payload[0])),
            None,
        )
        if target is None:
            raise PortError(f"term row without meta for rank {payload[0]}")
        target["rows"].append(
            {
                "rank": int(payload[1]),
                "chunk_id": int(payload[2]),
                "document_id": int(payload[3]),
                "score": float(payload[4]),
            }
        )
    elif item == "term.error":
        target = next(
            (entry for entry in record["terms"] if entry["term_rank"] == int(payload[0])),
            None,
        )
        if target is not None:
            target["error"] = payload[1]
    elif item == "interleave":
        record["interleave"].append(
            {
                "rank": int(payload[0]),
                "chunk_id": int(payload[1]),
                "document_id": int(payload[2]),
                "score": float(payload[3]),
                "expansion_term": payload[4],
                "expansion_term_rank": int(payload[5]),
                "expansion_bm25_rank": int(payload[6]),
            }
        )
    else:
        raise PortError(f"unknown dump item {item!r}")
