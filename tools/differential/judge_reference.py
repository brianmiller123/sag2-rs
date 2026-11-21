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

`context` is pinned to `None`: the multi-turn branches are a separate plan row
(`plans/judge-loop-parity.md` §6 B2-p5).
"""

from __future__ import annotations

import asyncio
import inspect
import json

import query_reference
from compare_query import COLLATOR_STUB

#: The `jev_model` both halves of the shared judge stamp.
PARITY_MODEL = "parity-stub"


class ParityJudge:
    """The shared judge: `score` only, no client construction, no network."""

    async def score(
        self,
        query: str,
        candidates: list[dict],
        evidence: list[dict],
        *,
        context: dict | None = None,
    ) -> tuple[list[dict], dict]:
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
    is what lets the comparator record a tie-order difference as the
    reference-side substitution it is (`compare_judge._collation_only`).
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
    except Exception as error:  # noqa: BLE001 - the reference's own error is the datum
        record["error"] = query_reference.error_identity(error)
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
