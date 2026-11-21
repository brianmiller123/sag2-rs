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

Only a documented failure — a `RECORDED_ERRORS` class raised from the
documented `sag2.py` site with the documented shape — becomes the reference's
error datum.  The decision is anchored to the exception's own traceback, the
same `call_path` the query stage records: a string-keyed `KeyError` must come
from `repair_names`' alias lookup, and an FTS5 parser message must come from a
statement that executes `MATCH`.  Anything else is a driver bug and raises
`DriverBug`, which `run.py` reports as a harness failure (exit 3) instead of
letting a bug on both sides read as agreement.

`context` is pinned to `None`: the multi-turn branches are a separate plan row
(`plans/judge-loop-parity.md` §6 B2-p5).
"""

from __future__ import annotations

import asyncio
import inspect
import json
import sqlite3

import query_reference
from compare_query import COLLATOR_STUB, REFUSAL_FRAMES

#: The `jev_model` both halves of the shared judge stamp.
PARITY_MODEL = "parity-stub"

#: The exception classes `search_sag2` raises for a *documented* search failure.
#: The class alone is not enough: [`is_documented_failure`] also requires the
#: recorded traceback path and message shape, so `ValueError("boom")`, a
#: materialisation `KeyError` (`seed["jev_score"]`, `sag2.py:606`) or a schema
#: `sqlite3` error from this driver is a `DriverBug`, not comparable data.  A
#: `TypeError` or `AttributeError` on both sides would otherwise read as
#: agreement.
RECORDED_ERRORS = (ValueError, KeyError, sqlite3.Error)

#: `sag2.py:942` raises this `ValueError` when `max_hops` is outside `0..=2`.
#: The matrix never asks for one, but a bad driver parameter must still become
#: an error datum instead of aborting the harness.
HOP_GUARD_MESSAGE = "SAG2 supports at most two expansion rounds"

#: The innermost `sag2.py` frame that raises [`HOP_GUARD_MESSAGE`].  The message
#: alone is not an anchor: the same text raised anywhere else is a driver bug.
HOP_GUARD_FRAME = "sag2.py:942:search_sag2"

#: The `repair_names` alias lookup's documented call paths.  `search_sag2`
#: reaches `repair_names` from `match_query` (`sag2.py:954` -> `:421`) and from
#: `retrieve_expansion` (`sag2.py:958` -> `:672`); both continue through
#: `repair_names` (`:418`) into `replace` (`:411`), which is the refusal the
#: query stage anchors on (`compare_query.REFUSAL_FRAMES`).  A `KeyError` from
#: any other path is the unrelated materialisation lookup (`seed["jev_score"]`,
#: `sag2.py:606`; `candidate["title"]`, ...), not a comparable refusal.
REFUSAL_PATHS = (
    REFUSAL_FRAMES,
    ("sag2.py:421:match_query", *REFUSAL_FRAMES[-2:]),
)

#: The `sag2.py` frames that execute an FTS5 `MATCH` expression.  The parser's
#: refusals for the query shapes the differential sends (`""`, `"`, `NEAR(`,
#: `a:`, `*`, `AND`, `-`) surface only from one of these statements.  The
#: message alone cannot classify a `sqlite3.Error`: `no such column: ` is also
#: what a plain schema error (`SELECT nope FROM chunks`) says.
MATCH_FRAMES = frozenset(
    {
        "sag2.py:446:has_match",
        "sag2.py:478:_retrieve_snapshot",
        "sag2.py:512:_retrieve_snapshot",
        "sag2.py:520:_retrieve_snapshot",
        "sag2.py:570:_frequency_batch",
        "sag2.py:579:frequency",
        "sag2.py:693:retrieve_expansion",
    }
)

#: The FTS5 expression parser's text, compared against the whitespace-collapsed
#: detail [`query_reference.error_identity`] records.  `unknown special query: `
#: is emitted with a trailing space (`MATCH '*'`), which the collapse removes,
#: so the signature carries only the colon.
FTS5_MESSAGE_PREFIXES = (
    "fts5: syntax error near ",
    "unterminated string",
    "no such column: ",
    "unknown special query:",
)


class DriverBug(RuntimeError):
    """The reference driver raised outside its documented failure signatures."""


def _is_quoted(detail: str) -> bool:
    """Whether `detail` is a `KeyError`'s `repr` of a string key."""
    return len(detail) >= 2 and detail.startswith("'") and detail.endswith("'")


def is_documented_failure(identity: dict) -> bool:
    """Whether a recorded error identity is a documented search failure.

    Each accepted shape is tied to the site that produces it, using the
    `call_path` [`query_reference.error_identity`] records for the `sag2.py`
    frames:

    * the hop guard's `ValueError` ([`HOP_GUARD_FRAME`], `sag2.py:942`), by
      exact frame and message;
    * `repair_names`' alias lookup `KeyError` (`sag2.py:411`), only when the
      innermost frames are the documented path and the key is a quoted string;
    * the FTS5 parser's `sqlite3` errors, only from a frame that executes
      `MATCH` ([`MATCH_FRAMES`]) and with one of [`FTS5_MESSAGE_PREFIXES`].

    Everything else — a bare `ValueError`, a `KeyError` from a materialisation
    lookup, a schema/IO `sqlite3` error — is a driver bug.
    """
    detail = identity.get("detail", "")
    path = list(identity.get("call_path") or [])
    klass = identity.get("class")
    if klass == "ValueError":
        return detail == HOP_GUARD_MESSAGE and path[-1:] == [HOP_GUARD_FRAME]
    if klass == "key_error":
        return _is_quoted(detail) and any(
            path[-len(frames) :] == list(frames) for frames in REFUSAL_PATHS
        )
    if klass == "sqlite":
        return (
            bool(path)
            and path[-1] in MATCH_FRAMES
            and detail.startswith(FTS5_MESSAGE_PREFIXES)
        )
    return False


def documented_failure(error: BaseException) -> dict | None:
    """The recorded identity of a documented failure, or `None` for a bug."""
    if not isinstance(error, RECORDED_ERRORS):
        return None
    identity = query_reference.error_identity(error)
    return identity if is_documented_failure(identity) else None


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
        identity = documented_failure(error)
        if identity is None:
            raise DriverBug(
                f"{qid}: the reference driver raised "
                f"{type(error).__name__} outside its documented failure "
                f"signatures: {error}"
            ) from error
        # A documented search failure *is* the datum: the port's identity for
        # the same failure is compared against it.  `call_path` travels with the
        # record, so the anchor that classified it is visible in the dump.
        record["error"] = {
            **identity,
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
