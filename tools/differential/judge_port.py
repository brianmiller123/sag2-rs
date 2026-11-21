"""Port side of the judge-loop differential: drive `sag2-bench search-dump`.

The dump is a development surface (`crates/sag2-bench/src/search_dump.rs`);
parsing it back into the same record shape `judge_reference` produces lets the
comparator work on values, not on two text formats.  Floats were written with
Rust's `{:?}` (shortest round-trip), so `float()` recovers the exact bits, and
trace records were written with `sag2_json::compact_json`, so `json.loads`
recovers the same value types the reference's dicts hold (ints, floats,
strings, lists, objects).

`# corpus_fingerprint` is the fingerprint the index's `metadata.signature`
certifies; the harness asserts it against the corpus it built before the
reference side runs.
"""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

# The `#` keys the judge stage trusts; `compare_judge` checks them against the
# driver's parameters and the corpus fingerprint.
HEADER_KEYS = (
    "judge",
    "context",
    "corpus_fingerprint",
    "max_hops",
    "candidate_k",
    "seed_k",
    "expansion_term_limit",
)

TRACE_ITEMS = {"trace.retrieval": "retrieval", "trace.judge": "judge"}

#: The payload items `--context` adds.  `state`/`state_sha256` are one row per
#: hop; `questions`/`heading`/`batch` are one row per request, in request order.
PAYLOAD_STATE = "judge.payload.state"
PAYLOAD_STATE_SHA256 = "judge.payload.state_sha256"
PAYLOAD_QUESTIONS = "judge.payload.questions"
PAYLOAD_HEADING = "judge.payload.heading"
PAYLOAD_BATCH = "judge.payload.batch"

#: The dump items that carry one judge round's input, and the record key each
#: one appends to.  The first field is the hop, so a missing or duplicated row
#: is caught the same way trace positions are.
ROUND_ITEMS = {
    "judge.pool.ids": "pool_ids",
    "judge.pool.values": "pool_values",
    "judge.evidence.records": "evidence",
}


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
    max_hops: int,
    config: dict,
    query_text: dict[str, str] | None = None,
    explicit_flags: bool = True,
    context: Path | None = None,
) -> dict:
    """Run `search-dump` and parse it.

    `explicit_flags=False` omits `--candidate-k`/`--seed-k`/
    `--expansion-term-limit`, so the port's own default constants bind and the
    dump header is the only place they can be observed.
    """
    command = [
        str(bench),
        "search-dump",
        "--index",
        str(index),
        "--queries",
        str(queries),
        "--judge",
        "parity",
        "--max-hops",
        str(max_hops),
    ]
    if context is not None:
        command.extend(["--context", str(context)])
    if explicit_flags:
        command.extend(
            [
                "--candidate-k",
                str(config["candidate_k"]),
                "--seed-k",
                str(config["seed_k"]),
                "--expansion-term-limit",
                str(config["expansion_term_limit"]),
            ]
        )
    completed = subprocess.run(command, capture_output=True, text=True)
    if completed.returncode != 0:
        raise PortError(
            f"sag2-bench search-dump exited {completed.returncode}: "
            f"{(completed.stderr or completed.stdout).strip()}"
        )
    return parse(completed.stdout, query_text)


def _record(qid: str, query: str) -> dict:
    return {
        "qid": qid,
        "query": query,
        "error": None,
        "baseline": [],
        "candidates": [],
        "trace": [],
        "pool_ids": [],
        "pool_values": [],
        "evidence": [],
        "payloads": [],
        "usage": None,
        "algorithm": None,
    }


def _payload(record: dict, hop: int) -> dict:
    """The accumulator for one hop's payload rows."""
    payloads = record["payloads"]
    while len(payloads) <= hop:
        payloads.append({"questions": [], "heading": [], "batches": []})
    return payloads[hop]


def _finalise_payloads(qid: str, record: dict) -> None:
    """Fold the per-request rows into the hop's comparable payload surface.

    `questions` is the ordered union of every batch's questions as one
    compact-JSON object (batch boundaries are a non-goal), `heading` the
    concatenated `candidate_heading` flags and `batches` the recorded sizes.
    """
    payloads = record["payloads"]
    if not payloads:
        return
    hops = len(record["pool_ids"])
    if len(payloads) != hops:
        raise PortError(
            f"query {qid!r} recorded payloads for {len(payloads)} hop(s), but "
            f"{hops} judge round(s)"
        )
    for hop, entry in enumerate(payloads):
        if entry.get("state") is None or entry.get("state_sha256") is None:
            raise PortError(f"query {qid!r} hop {hop} has no payload state row")
        questions: dict = {}
        heading: list[bool] = []
        for raw in entry["questions"]:
            parsed = json.loads(raw)
            if not isinstance(parsed, dict):
                raise PortError(f"query {qid!r} hop {hop} questions are not an object")
            questions.update(parsed)
        for raw in entry["heading"]:
            parsed = json.loads(raw)
            if not isinstance(parsed, list):
                raise PortError(f"query {qid!r} hop {hop} heading is not an array")
            heading.extend(bool(flag) for flag in parsed)
        record["payloads"][hop] = {
            "state": entry["state"],
            "state_sha256": entry["state_sha256"],
            "questions": json.dumps(
                questions, ensure_ascii=False, separators=(",", ":")
            ),
            "heading": heading,
            "batches": [int(size) for size in entry["batches"]],
        }


def _error(payload: list[str]) -> dict:
    if len(payload) != 2:
        raise PortError(f"an error row needs a class and a detail, found {payload!r}")
    return {"class": payload[0], "detail": payload[1]}


def parse(text: str, queries: dict[str, str] | None = None) -> dict:
    """Parse the dump TSV into `{"queries": {qid: record}, "meta": header}`.

    Rows are split on `"\n"` — never `str.splitlines()`.  A `--context` run
    records the judge state, which carries caller text verbatim
    (`previous_decisions`, `retrieval_history`, `original_question`, passage
    text), and `compact_json` leaves U+0085, U+2028 and U+2029 literal.
    `splitlines()` breaks on those three code points (and on U+000B/U+000C),
    turning one row into fragments; the dump's own escape only encodes `\\`,
    `\\t`, `\\n` and `\\r`, so `"\n"` is the only row separator that cannot
    appear inside a field.
    """
    records: dict[str, dict] = {}
    meta: dict[str, str] = {}
    queries = queries or {}
    for line in text.split("\n"):
        if not line:
            continue
        if line.startswith("#"):
            key, _, value = line[1:].strip().partition(" ")
            if key in HEADER_KEYS:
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
    for qid, record in records.items():
        if record["error"] is not None:
            continue
        _finalise_payloads(qid, record)
        absent = [
            field
            for field in ("usage", "algorithm")
            if record[field] is None
        ]
        if absent:
            raise PortError(
                f"query {qid!r} is missing the {', '.join(absent)} row(s); "
                "the dump is incomplete"
            )
    return {"queries": records, "meta": meta}


def apply(record: dict, item: str, payload: list[str]) -> None:
    if item == "baseline":
        record["baseline"].append(
            {
                "rank": int(payload[0]),
                "id": int(payload[1]),
                "document_id": int(payload[2]),
            }
        )
    elif item == "candidate":
        record["candidates"].append(
            {
                "rank": int(payload[0]),
                "id": int(payload[1]),
                "document_id": int(payload[2]),
                "hop": int(payload[3]),
                "jev_score": float(payload[4]),
                "fusion_score": float(payload[5]),
                "previous_jev_score": (
                    None if payload[6] == "null" else float(payload[6])
                ),
            }
        )
    elif item in TRACE_ITEMS:
        position = int(payload[0])
        if position != len(record["trace"]):
            raise PortError(
                f"{item} row is at position {position}, but {len(record['trace'])} "
                "trace records were already read"
            )
        raw = payload[1]
        parsed = json.loads(raw)
        kind = TRACE_ITEMS[item]
        if "stage" not in parsed:
            raise PortError(f"{item} record has no stage: {raw!r}")
        actual = "judge" if parsed["stage"] == "jev" else "retrieval"
        if actual != kind:
            raise PortError(
                f"{item} row carries a {actual!r} stage; the item says {kind!r}"
            )
        record["trace"].append({"kind": kind, "record": parsed})
    elif item in ROUND_ITEMS:
        key = ROUND_ITEMS[item]
        hop = int(payload[0])
        if hop != len(record[key]):
            raise PortError(
                f"{item} row is at hop {hop}, but {len(record[key])} round(s) "
                "were already read"
            )
        record[key].append(json.loads(payload[1]))
    elif item in (PAYLOAD_STATE, PAYLOAD_STATE_SHA256):
        hop = int(payload[0])
        entry = _payload(record, hop)
        key = "state" if item == PAYLOAD_STATE else "state_sha256"
        if entry.get(key) is not None:
            raise PortError(f"{item} repeats hop {hop}")
        entry[key] = payload[1]
    elif item in (PAYLOAD_QUESTIONS, PAYLOAD_HEADING, PAYLOAD_BATCH):
        hop = int(payload[0])
        batch = int(payload[1])
        entry = _payload(record, hop)
        key = {
            PAYLOAD_QUESTIONS: "questions",
            PAYLOAD_HEADING: "heading",
            PAYLOAD_BATCH: "batches",
        }[item]
        if batch != len(entry[key]):
            raise PortError(
                f"{item} row is at batch {batch}, but {len(entry[key])} were "
                "already read"
            )
        entry[key].append(payload[2])
    elif item == "usage":
        record["usage"] = {
            "requests": int(payload[0]),
            "judgments": int(payload[1]),
            "input_tokens": int(payload[2]),
            "output_tokens": int(payload[3]),
            "batches": int(payload[4]),
        }
    elif item == "algorithm":
        record["algorithm"] = payload[0]
    elif item == "error":
        record["error"] = _error(payload)
    else:
        raise PortError(f"unknown dump item {item!r}")
