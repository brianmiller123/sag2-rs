"""Port side of the query-result differential: drive `sag2-bench dump`.

The dump is a development surface (`crates/sag2-bench/src/dump.rs`); parsing it
back into the same record shape `query_reference` produces lets the comparator
work on values, not on two text formats.  Floats were written with Rust's `{:?}`
(shortest round-trip), so `float()` recovers the exact bits.

Errors are parsed into `{"class", "detail"}` identities: the class is the
dump's cross-implementation vocabulary (`sqlite`, `missing_chunk`, …), and the
comparator compares identities rather than two languages' error spellings.  The
The `#` header is authoritative for the parameters the dump actually ran with
(`limit`, `max_hops`, `seed_k`, `expansion_term_limit`); a dump without one is
malformed, and `compare_query.compare_parameters` reports a driver/header
mismatch as a comparison error.

The header also states the index's effective mode: `# source_dir <tree>` is
emitted only for a contentless (`source_dir`) reader, and never for a
materialised one (`dump.rs`).  A materialised replay passes no `--source-dir`,
so a dump that claims the other mode is a harness/mode mismatch, not a row
difference: [`parse`] refuses it rather than silently comparing two different
surfaces.  A contentless replay asks for the header explicitly with
`expect_source_dir=True`.
"""

from __future__ import annotations

import subprocess
from pathlib import Path

# `sag2-bench` exit codes (`main.rs`): 0 success, 2 usage error, 3 runtime.
PANIC_EXIT = 101

# The `#` keys the query stage trusts; `compare_query` checks them against the
# driver's parameters.
HEADER_KEYS = ("limit", "max_hops", "seed_k", "expansion_term_limit")

# The mode marker: present exactly when the dump materialised from a source
# tree (`dump.rs` emits it only for a contentless index).
MODE_KEY = "source_dir"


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
        "terms_error": None,
        "frequency": {},
        "frequency_errors": {},
        "hop0": [],
        "pruning": None,
        "retrieve_error": None,
        "expansion": [],
        "expansion_terms_error": None,
        "expansion_retrieve_error": None,
        "terms": [],
        "interleave": [],
    }


def _error(payload: list[str]) -> dict:
    if len(payload) != 2:
        raise PortError(f"an error row needs a class and a detail, found {payload!r}")
    return {"class": payload[0], "detail": payload[1]}


def parse(
    text: str,
    queries: dict[str, str] | None = None,
    expect_source_dir: bool = False,
) -> dict:
    """Parse the dump TSV into `{"queries": {qid: record}, "meta": header}`.

    `expect_source_dir` is the replay's mode: `False` (a materialised run)
    refuses a `# source_dir` header, `True` (a contentless run) requires it.
    Either mismatch is a [`PortError`]; the dump and the replay describe
    different readers, so no row comparison is meaningful.
    """
    records: dict[str, dict] = {}
    meta: dict[str, str] = {}
    mode: str | None = None
    queries = queries or {}
    for line in text.splitlines():
        if not line:
            continue
        if line.startswith("#"):
            key, _, value = line[1:].strip().partition(" ")
            if key == MODE_KEY:
                mode = value.strip()
            elif key in HEADER_KEYS:
                meta[key] = value.strip()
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
    missing = [key for key in HEADER_KEYS if key not in meta]
    if missing:
        raise PortError(f"dump header is missing {missing}")
    if expect_source_dir and mode is None:
        raise PortError(
            "the dump has no `# source_dir` header: a materialised dump cannot be "
            "compared as a contentless read"
        )
    if not expect_source_dir and mode is not None:
        raise PortError(
            "the dump carries `# source_dir` "
            f"({mode!r}): a contentless read cannot be compared as a materialised dump"
        )
    return {"queries": records, "meta": meta}


def apply(record: dict, item: str, payload: list[str]) -> None:
    if item == "expression":
        record["expression"] = payload[0]
    elif item == "expression.error":
        record["expression_error"] = _error(payload)
    elif item == "terms.error":
        record["terms_error"] = _error(payload)
    elif item == "frequency":
        record["frequency"][payload[0]] = int(payload[1])
    elif item == "frequency.error":
        record["frequency_errors"][payload[0]] = _error(payload[1:])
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
        record["pruning"] = {"decision": payload[0]}
    elif item == "retrieve.error":
        record["retrieve_error"] = _error(payload)
    elif item == "expansion.counts":
        name_present = int(payload[6])
        if name_present not in (0, 1):
            raise PortError(f"expansion.counts name flag is not 0/1: {payload[6]!r}")
        record["expansion"].append(
            {
                "term_rank": int(payload[0]),
                "term": payload[1],
                "kind": payload[2],
                "term_frequency": int(payload[3]),
                "document_frequency": int(payload[4]),
                "seed_document_id": int(payload[5]),
                "name": payload[7] if name_present else None,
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
        if target["term"] != payload[1]:
            raise PortError(
                f"expansion.floats term {payload[1]!r} does not match rank {rank} "
                f"({target['term']!r})"
            )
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
    elif item == "expansion.terms.error":
        record["expansion_terms_error"] = _error(payload)
    elif item == "expansion.retrieve.error":
        record["expansion_retrieve_error"] = _error(payload)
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
        # A dropped error would make "the port errored" look like "the port
        # succeeded"; an unresolvable row is a malformed dump, not silence.
        target = next(
            (entry for entry in record["terms"] if entry["term_rank"] == int(payload[0])),
            None,
        )
        if target is None:
            raise PortError(f"term.error without meta for rank {payload[0]}")
        target["error"] = _error(payload[1:])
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
