"""Reference side of the judge-loop differential: `search_sag2` + shared judge.

The reference's only real judge is [`JevClient`], whose `score` is reached
through a network request.  `search_sag2` touches the client exactly once per
hop (`sag2.py:1007`) and only through `client.score(query, pool, evidence)`, so
a duck-typed object implementing `score` is a complete substitute: no client is
constructed, no `tiktoken` encoding is needed and no network path runs.

[`ParityJudge`] is the Python half of a shared deterministic function; the Rust
half is `ParityJudge` in `crates/sag2-bench/src/search_dump.rs`.  Both compute

```text
jev_score = (sum(utf8(title + "\\n" + content)) % 997) / 997.0
jev_model = "parity-stub"
```

The byte sum is an integer, `s % 997` is exactly representable in `f64`, and
IEEE-754 division is deterministically rounded, so the two sides are
bit-identical.  The score is a function of the candidate's own text only: it
cannot hide an ordering difference, and it does not depend on the pool order the
loop is being tested for.

The trace records are returned exactly as `search_sag2` built them — the
driver observes, it does not normalise.  That includes Python's own types: a
zero `query_context_score` is the `int` `0` there, because
`max(context_scores.get(word, 0), context)` returns its first argument when
both are equal (`sag2.py:641`), while the port's field is `f64`.  The
comparator compares numbers by the bits of their value, so that difference is
not a divergence; every id, count and string is still compared exactly.

`ParityJudge` also records its own input — the ordered pool and each pooled
id's carried `jev_score`, plus the evidence list with its hop-2
`previous_jev_score` attach.  `search_sag2` exposes neither in its trace, and
`JudgeTrace.scores` is the *ranked* view, so this is the only place the pool
order and the duplicate-replace value can be observed.

Only a documented failure — one of `RECORDED_ERRORS` *and* a message matching
`_is_documented_failure`'s signatures — becomes the reference's error datum.
Anything else is a driver bug and raises `DriverBug`, which `run.py` reports as
a harness failure (exit 3) instead of letting a bug on both sides read as
agreement.

`context` is pinned to `None`: the multi-turn branches are a separate plan row
(`plans/judge-loop-parity.md` §6 B2-p5).
"""

from __future__ import annotations

import asyncio
import inspect
import json
import sqlite3

import query_reference
from compare_query import COLLATOR_STUB

#: The `jev_model` both halves of the shared judge stamp.
PARITY_MODEL = "parity-stub"

#: The exception classes `search_sag2` raises for a *documented* search failure.
#: The class alone is not enough: [`_is_documented_failure`] also requires the
#: message to be one of the signatures below, so `ValueError("boom")` or a
#: schema/IO `sqlite3` error from this driver is a `DriverBug`, not comparable
#: data.  A `TypeError` or `AttributeError` on both sides would otherwise read
#: as agreement.
RECORDED_ERRORS = (ValueError, KeyError, sqlite3.Error)

#: `sag2.py:942` raises this `ValueError` when `max_hops` is outside `0..=2`.
#: The matrix never asks for one, but a bad driver parameter must still become
#: an error datum instead of aborting the harness.
HOP_GUARD_MESSAGE = "SAG2 supports at most two expansion rounds"

#: The FTS5 expression parser's text.  `search_sag2` executes `match_query`'s
#: expression against `chunk_fts` in `has_match` (`sag2.py:447`) and
#: `_retrieve_snapshot` (`sag2.py:497`); the parser's own refusals for the
#: query shapes the differential sends (`""`, `"`, `NEAR(`, `a:`, `*`, `AND`,
#: `-`) are these four messages.  The query stage already compares the empty
#: query's `fts5: syntax error near ""` by identity.
FTS5_MESSAGE_PREFIXES = (
    "fts5: syntax error near ",
    "unterminated string",
    "no such column: ",
    "unknown special query: ",
)


class DriverBug(RuntimeError):
    """The reference driver raised outside its documented failure signatures."""


def _is_documented_failure(error: BaseException) -> bool:
    """Whether `error` is one of the reference's documented search failures.

    Each accepted shape is tied to the line that produces it:

    * the hop guard's `ValueError` (`sag2.py:942`);
    * the FTS5 parser's `sqlite3` errors (`sag2.py:447`/`:497`), matching
      [`FTS5_MESSAGE_PREFIXES`];
    * `repair_names`' alias lookup `KeyError` (`sag2.py:411`), whose message is
      the key's `repr`; a documented refusal key is therefore a quoted string,
      the same shape `query_reference.is_documented_refusal` requires.

    Everything else — a bare `ValueError`, an int-keyed `KeyError`, a
    schema/IO `sqlite3` error — is a driver bug.
    """
    if not isinstance(error, RECORDED_ERRORS):
        return False
    message = " ".join(str(error).split())
    if isinstance(error, ValueError):
        return message == HOP_GUARD_MESSAGE
    if isinstance(error, KeyError):
        return len(message) >= 2 and message.startswith("'") and message.endswith("'")
    return message.startswith(FTS5_MESSAGE_PREFIXES)


class ParityJudge:
    """The shared judge: `score` only, no client construction, no network.

    The judge also records what it was handed.  `search_sag2` only exposes the
    pool through this call, and `JudgeTrace.scores` is the *ranked* view, so the
    pool order, the value a duplicate kept and the evidence payload can only be
    observed here.  `jev_score` presence follows the reference's own marker: a
    candidate a previous round scored carries the key, a raw hit does not.
    """

    def __init__(self) -> None:
        self.rounds: list[dict] = []

    async def score(
        self,
        query: str,
        candidates: list[dict],
        evidence: list[dict],
        *,
        context: dict | None = None,
    ) -> tuple[list[dict], dict]:
        self.rounds.append(
            {
                "ids": [candidate["id"] for candidate in candidates],
                "values": [
                    candidate["jev_score"] if "jev_score" in candidate else None
                    for candidate in candidates
                ],
                "evidence": [
                    {
                        "id": candidate["id"],
                        "title": candidate["title"],
                        "jev_score": candidate.get("jev_score"),
                        "previous_jev_score": candidate.get("previous_jev_score"),
                    }
                    for candidate in evidence
                ],
            }
        )
        scored = []
        for candidate in candidates:
            text = candidate["title"] + "\n" + candidate["content"]
            total = sum(text.encode("utf-8"))
            scored.append(
                {**candidate, "jev_score": (total % 997) / 997.0, "jev_model": PARITY_MODEL}
            )
        return scored, {
            "requests": 1,
            "judgments": len(candidates),
            "batches": [],
            "input_tokens": 0,
            "output_tokens": 0,
        }


def defaults(sag2) -> tuple[int, int, int]:
    """The reference's own `candidate_k`, `seed_k`, `expansion_term_limit`.

    Read from `search_sag2`'s signature rather than copied here, so the
    "defaults" configuration is the reference's declared one and the dump
    header is checked against it (`compare_judge.compare_parameters`).
    """
    parameters = inspect.signature(sag2.search_sag2).parameters
    return (
        int(parameters["candidate_k"].default),
        int(parameters["seed_k"].default),
        int(parameters["expansion_term_limit"].default),
    )


def signature(index) -> str:
    """The reference index's `metadata.signature`."""
    return index.db.execute("SELECT signature FROM metadata").fetchone()[0]


def corpus_fingerprint(index) -> str:
    """The corpus sha256 the index's signature certifies (`sag2.py:211-220`)."""
    return json.loads(signature(index))[0]


def collator_label() -> str:
    """The collator the reference sorted expansion terms with.

    `reference.py` installs the code-point stub when `pyuca` is absent, which
    is what lets the comparator record a tied-run difference as the
    reference-side substitution it is (`compare_judge._collation`).
    """
    import pyuca

    collator = pyuca.Collator
    if getattr(collator, "SAG2_STUB", False):
        return COLLATOR_STUB
    return getattr(collator, "UCA_VERSION", "unknown")


def _record(sag2, index, qid: str, query: str, config: dict, max_hops: int) -> dict:
    record = {
        "qid": qid,
        "query": query,
        "error": None,
        "baseline": [],
        "candidates": [],
        "trace": [],
        "pool_ids": [],
        "pool_values": [],
        "evidence": [],
        "usage": None,
        "algorithm": None,
    }
    judge = ParityJudge()
    try:
        result = asyncio.run(
            sag2.search_sag2(
                index,
                judge,
                query,
                candidate_k=config["candidate_k"],
                seed_k=config["seed_k"],
                max_hops=max_hops,
                expansion_term_limit=config["expansion_term_limit"],
            )
        )
    except Exception as error:  # noqa: BLE001 - classified by documented signature
        # Only a documented failure is comparable data: a bug in this driver
        # would read as agreement if the port happened to raise the same class.
        if not _is_documented_failure(error):
            raise DriverBug(
                f"{qid}: the reference driver raised "
                f"{type(error).__name__} outside its documented failure "
                f"signatures: {error}"
            ) from error
        # A documented search failure *is* the datum: the port's identity for
        # the same failure is compared against it.
        record["error"] = {
            **query_reference.error_identity(error),
            "reason": "search_sag2 raised a documented search error",
        }
        return record
    record["baseline"] = [
        {"rank": rank, "id": candidate["id"], "document_id": candidate["document_id"]}
        for rank, candidate in enumerate(result["baseline"])
    ]
    record["candidates"] = [
        {
            "rank": rank,
            "id": candidate["id"],
            "document_id": candidate["document_id"],
            "hop": candidate["hop"],
            "jev_score": candidate["jev_score"],
            "fusion_score": candidate["fusion_score"],
            "previous_jev_score": candidate.get("previous_jev_score"),
        }
        for rank, candidate in enumerate(result["candidates"])
    ]
    record["trace"] = [
        {
            "kind": "judge" if entry["stage"] == "jev" else "retrieval",
            "record": entry,
        }
        for entry in result["trace"]
    ]
    judge_hops = [
        entry["record"]["hop"]
        for entry in record["trace"]
        if entry["kind"] == "judge"
    ]
    if judge_hops != list(range(len(judge_hops))):
        raise DriverBug(f"{qid}: judge trace hops are not 0..n: {judge_hops!r}")
    if len(judge.rounds) != len(judge_hops):
        raise DriverBug(
            f"{qid}: the judge scored {len(judge.rounds)} round(s), but the "
            f"trace holds {len(judge_hops)} judge record(s)"
        )
    record["pool_ids"] = [round["ids"] for round in judge.rounds]
    record["pool_values"] = [round["values"] for round in judge.rounds]
    record["evidence"] = [round["evidence"] for round in judge.rounds]
    usage = result["jev_usage"]
    record["usage"] = {
        "requests": usage["requests"],
        "judgments": usage["judgments"],
        "input_tokens": usage["input_tokens"],
        "output_tokens": usage["output_tokens"],
        "batches": len(usage["batches"]),
    }
    record["algorithm"] = result["algorithm"]
    return record


def dump(
    sag2,
    index,
    queries: list[tuple[str, str]],
    config: dict,
    max_hops: int,
) -> dict:
    """Run `search_sag2` for every query and return the comparable surface.

    The returned dict is `{"queries", "corpus_fingerprint", "signature",
    "environment"}`.  `corpus_fingerprint` is read from the index's own
    signature, so it certifies the corpus the run actually searched.
    """
    return {
        "queries": {
            qid: _record(sag2, index, qid, query, config, max_hops)
            for qid, query in queries
        },
        "corpus_fingerprint": corpus_fingerprint(index),
        "signature": signature(index),
        "environment": {
            "judge": PARITY_MODEL,
            "collator": collator_label(),
            "candidate_k": config["candidate_k"],
            "seed_k": config["seed_k"],
            "expansion_term_limit": config["expansion_term_limit"],
            "max_hops": max_hops,
        },
    }
