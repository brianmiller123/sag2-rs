"""Compare the reference and port query surfaces item by item.

Both drivers produce the same record shape per query (see
`query_reference.query_record`).  This module compares:

* ids, order, counts and strings exactly;
* every float by its `f64` bit pattern (`struct.pack("<d")`), reporting the ULP
  distance when the bits differ;
* the expansion term list as a sequence (the reference sorts it by
  `(-score, UCA key)`, the port by its own copy of the same collation).

An error on both sides (the reference raised, the port reported an error) is
agreement: the two error texts are not comparable, and the reference is the
behavioural oracle.  A one-sided error is a divergence.
"""

from __future__ import annotations

import struct

# The expansion record's exact fields (ids, kinds, counts, strings).
EXPANSION_EXACT = (
    "term",
    "kind",
    "term_frequency",
    "document_frequency",
    "seed_document_id",
    "name",
)
# The expansion record's float fields, compared by bits.
EXPANSION_FLOATS = (
    "idf",
    "query_context_score",
    "unweighted_score",
    "score",
    "seed_weight",
    "seed_jev_score",
)

# One per table row; `item` carries the aggregate name the summary counts.
HOP0_IDS = "query.hop0.ids"
HOP0_DOCUMENTS = "query.hop0.document_ids"
HOP0_SCORES = "query.hop0.scores"
EXPANSION_TERMS = "query.expansion.terms"
TERM_IDS = "query.term.rows.ids"
TERM_SCORES = "query.term.rows.scores"
INTERLEAVE_ORDER = "query.interleave.order"
INTERLEAVE_SCORES = "query.interleave.scores"

# A reference-side refusal the port deliberately does not emulate: the
# reference's `regex` V0 folding matches an alias whose `str.casefold()` is not
# an alias key, so `repair_names` raises `KeyError` (`expand.rs`'s
# `NamePattern` documents the measured divergence and the decision not to embed
# a second folding table).  Such a query is recorded, not counted as a port
# divergence; the expansion surface is unverified for it.
REFERENCE_REFUSAL_PREFIX = "KeyError: "
REFERENCE_REFUSAL_MECHANISM = (
    "reference `regex` V0 case folding matched an alias whose "
    "`str.casefold()` is not an alias key; `repair_names` raises KeyError "
    "(expand.rs `NamePattern` records the port's non-emulation)"
)

TABLE_ITEMS = (
    "query.expression",
    "query.error",
    "query.reference_refusal",
    "query.frequency",
    "query.hop0.count",
    HOP0_IDS,
    HOP0_DOCUMENTS,
    HOP0_SCORES,
    "query.pruning.decision",
    "query.pruning.ids",
    "query.expansion.count",
    EXPANSION_TERMS,
    "query.expansion.counts",
    "query.expansion.floats",
    "query.terms.count",
    "query.term.meta",
    TERM_IDS,
    TERM_SCORES,
    "query.interleave.count",
    INTERLEAVE_ORDER,
    INTERLEAVE_SCORES,
)


def float_bits(value: float) -> bytes:
    return struct.pack("<d", float(value))


def ulp_distance(left: float, right: float) -> int:
    """The distance between two floats in representable steps.

    Negative values are mapped onto the ordered integer line so `-0.0` and
    `+0.0` sit at the same point; their bits still differ, which the caller
    reports separately.
    """
    left_int = struct.unpack("<q", struct.pack("<d", float(left)))[0]
    right_int = struct.unpack("<q", struct.pack("<d", float(right)))[0]
    if left_int < 0:
        left_int = -(left_int & 0x7FFFFFFFFFFFFFFF)
    if right_int < 0:
        right_int = -(right_int & 0x7FFFFFFFFFFFFFFF)
    return abs(left_int - right_int)


def _display(value) -> str:
    text = repr(value)
    return text if len(text) <= 200 else f"{text[:200]}... ({len(text)} chars)"


def _add(
    divergences: list[dict],
    item: str,
    query: str,
    expected,
    actual,
    context: str = "",
    ulp: int | None = None,
    reference_side: bool = False,
    mechanism: str | None = None,
) -> None:
    divergence = {
        "item": item,
        "family": item,
        "query": query,
        "context": context,
        "expected": _display(expected),
        "actual": _display(actual),
    }
    if ulp is not None:
        divergence["ulp"] = ulp
    if reference_side:
        divergence["reference_side"] = True
    if mechanism is not None:
        divergence["mechanism"] = mechanism
    divergences.append(divergence)


def _add_float(
    divergences: list[dict],
    item: str,
    query: str,
    expected: float,
    actual: float,
    context: str,
) -> None:
    if float_bits(expected) == float_bits(actual):
        return
    _add(
        divergences,
        item,
        query,
        f"{expected!r} ({float_bits(expected).hex()})",
        f"{actual!r} ({float_bits(actual).hex()})",
        context=context,
        ulp=ulp_distance(expected, actual),
    )


def _compare_sequence(
    divergences: list[dict],
    item: str,
    query: str,
    expected: list,
    actual: list,
    context: str,
) -> None:
    if expected == actual:
        return
    for position, (left, right) in enumerate(zip(expected, actual)):
        if left != right:
            _add(
                divergences,
                item,
                query,
                left,
                right,
                context=f"{context}[{position}]",
            )
            return
    _add(
        divergences,
        item,
        query,
        f"{len(expected)} entries",
        f"{len(actual)} entries",
        context=context,
    )


def _both_errors(expected: dict, actual: dict, field: str) -> bool:
    """Whether both sides failed on `field` (agreement) and nothing compares."""
    left, right = expected[field], actual[field]
    if left and right:
        return True
    return False


def compare(reference: dict, port: dict) -> list[dict]:
    """Every divergence between the two query surfaces, in a stable order."""
    divergences: list[dict] = []
    for qid, expected in reference.items():
        if qid not in port:
            _add(divergences, "query.missing", expected["query"], "present", "<missing>", context=qid)
            continue
        _compare_record(divergences, qid, expected, port[qid])
    for qid, actual in port.items():
        if qid not in reference:
            _add(divergences, "query.unexpected", actual["query"], "<missing>", "present", context=qid)
    return divergences


def _compare_record(divergences: list[dict], qid: str, expected: dict, actual: dict) -> None:
    query = expected["query"] or actual["query"]

    if _both_errors(expected, actual, "expression_error"):
        return
    if expected["expression_error"] or actual["expression_error"]:
        _add(
            divergences,
            "query.expression",
            query,
            expected["expression_error"] or expected["expression"],
            actual["expression_error"] or actual["expression"],
            context=qid,
        )
        return
    if expected["expression"] != actual["expression"]:
        _add(
            divergences,
            "query.expression",
            query,
            expected["expression"],
            actual["expression"],
            context=qid,
        )

    if expected["frequency"] != actual["frequency"]:
        for term in sorted(set(expected["frequency"]) | set(actual["frequency"])):
            left = expected["frequency"].get(term, "<missing>")
            right = actual["frequency"].get(term, "<missing>")
            if left != right:
                _add(
                    divergences,
                    "query.frequency",
                    query,
                    left,
                    right,
                    context=f"{qid}:{term}",
                )
                break
    for term in sorted(set(expected["frequency_errors"]) | set(actual["frequency_errors"])):
        left = expected["frequency_errors"].get(term)
        right = actual["frequency_errors"].get(term)
        if (left is None) != (right is None):
            _add(
                divergences,
                "query.error",
                query,
                left or "<no error>",
                right or "<no error>",
                context=f"{qid}:frequency:{term}",
            )

    if _both_errors(expected, actual, "retrieve_error"):
        return
    if expected["retrieve_error"] or actual["retrieve_error"]:
        _add(
            divergences,
            "query.error",
            query,
            expected["retrieve_error"] or "<no error>",
            actual["retrieve_error"] or "<no error>",
            context=f"{qid}:retrieve",
        )
        return

    _compare_hop0(divergences, qid, query, expected, actual)
    _compare_expansion(divergences, qid, query, expected, actual)


def _compare_hop0(
    divergences: list[dict], qid: str, query: str, expected: dict, actual: dict
) -> None:
    left, right = expected["hop0"], actual["hop0"]
    if len(left) != len(right):
        _add(
            divergences,
            "query.hop0.count",
            query,
            len(left),
            len(right),
            context=qid,
        )
    _compare_sequence(
        divergences,
        HOP0_IDS,
        query,
        [row["chunk_id"] for row in left],
        [row["chunk_id"] for row in right],
        context=f"{qid}:hop0",
    )
    _compare_sequence(
        divergences,
        HOP0_DOCUMENTS,
        query,
        [row["document_id"] for row in left],
        [row["document_id"] for row in right],
        context=f"{qid}:hop0",
    )
    for position, (expected_row, actual_row) in enumerate(zip(left, right)):
        _add_float(
            divergences,
            HOP0_SCORES,
            query,
            expected_row["score"],
            actual_row["score"],
            context=f"{qid}:hop0[{position}]",
        )

    expected_pruning = expected["pruning"]
    actual_pruning = actual["pruning"]
    if expected_pruning is None or actual_pruning is None:
        if expected_pruning != actual_pruning:
            _add(
                divergences,
                "query.pruning.decision",
                query,
                expected_pruning,
                actual_pruning,
                context=qid,
            )
    else:
        if expected_pruning["decision"] != actual_pruning["decision"]:
            _add(
                divergences,
                "query.pruning.decision",
                query,
                expected_pruning["decision"],
                actual_pruning["decision"],
                context=qid,
            )
        _compare_sequence(
            divergences,
            "query.pruning.ids",
            query,
            expected_pruning["ids"],
            actual_pruning["ids"],
            context=f"{qid}:pruning",
        )


def split_reference_side(divergences: list[dict]) -> tuple[list[dict], list[dict]]:
    """Split port-side divergences from recorded reference-side refusals."""
    port = [item for item in divergences if not item.get("reference_side")]
    reference = [item for item in divergences if item.get("reference_side")]
    return port, reference


def _compare_expansion(
    divergences: list[dict], qid: str, query: str, expected: dict, actual: dict
) -> None:
    left_error, right_error = expected["expansion_error"], actual["expansion_error"]
    if left_error and right_error:
        return
    if left_error or right_error:
        if left_error and not right_error and left_error.startswith(REFERENCE_REFUSAL_PREFIX):
            _add(
                divergences,
                "query.reference_refusal",
                query,
                left_error,
                "<port result>",
                context=f"{qid}:expansion",
                reference_side=True,
                mechanism=REFERENCE_REFUSAL_MECHANISM,
            )
            return
        _add(
            divergences,
            "query.error",
            query,
            left_error or "<no error>",
            right_error or "<no error>",
            context=f"{qid}:expansion",
        )
        return

    left, right = expected["expansion"], actual["expansion"]
    if len(left) != len(right):
        _add(
            divergences,
            "query.expansion.count",
            query,
            len(left),
            len(right),
            context=qid,
        )
    _compare_sequence(
        divergences,
        EXPANSION_TERMS,
        query,
        [entry["term"] for entry in left],
        [entry["term"] for entry in right],
        context=f"{qid}:expansion",
    )
    for position, (expected_term, actual_term) in enumerate(zip(left, right)):
        for field in EXPANSION_EXACT:
            if expected_term[field] != actual_term[field]:
                _add(
                    divergences,
                    "query.expansion.counts",
                    query,
                    expected_term[field],
                    actual_term[field],
                    context=f"{qid}:expansion[{position}].{field}",
                )
        for field in EXPANSION_FLOATS:
            _add_float(
                divergences,
                "query.expansion.floats",
                query,
                expected_term[field],
                actual_term[field],
                context=f"{qid}:expansion[{position}].{field}",
            )

    expected_terms, actual_terms = expected["terms"], actual["terms"]
    if len(expected_terms) != len(actual_terms):
        _add(
            divergences,
            "query.terms.count",
            query,
            len(expected_terms),
            len(actual_terms),
            context=qid,
        )
    for position, (expected_query, actual_query) in enumerate(
        zip(expected_terms, actual_terms)
    ):
        for field in (
            "term_rank",
            "term",
            "kind",
            "match_expression",
            "ranking_expression",
            "retrieved_count",
        ):
            if expected_query[field] != actual_query[field]:
                _add(
                    divergences,
                    "query.term.meta",
                    query,
                    expected_query[field],
                    actual_query[field],
                    context=f"{qid}:term[{position}].{field}",
                )
        if (expected_query["error"] is None) != (actual_query["error"] is None):
            _add(
                divergences,
                "query.error",
                query,
                expected_query["error"] or "<no error>",
                actual_query["error"] or "<no error>",
                context=f"{qid}:term[{position}]",
            )
        expected_rows, actual_rows = expected_query["rows"], actual_query["rows"]
        if len(expected_rows) != len(actual_rows):
            _add(
                divergences,
                TERM_IDS,
                query,
                len(expected_rows),
                len(actual_rows),
                context=f"{qid}:term[{position}].count",
            )
        _compare_sequence(
            divergences,
            TERM_IDS,
            query,
            [row["chunk_id"] for row in expected_rows],
            [row["chunk_id"] for row in actual_rows],
            context=f"{qid}:term[{position}]",
        )
        for rank, (expected_row, actual_row) in enumerate(zip(expected_rows, actual_rows)):
            _add_float(
                divergences,
                TERM_SCORES,
                query,
                expected_row["score"],
                actual_row["score"],
                context=f"{qid}:term[{position}][{rank}]",
            )

    expected_hits, actual_hits = expected["interleave"], actual["interleave"]
    if len(expected_hits) != len(actual_hits):
        _add(
            divergences,
            "query.interleave.count",
            query,
            len(expected_hits),
            len(actual_hits),
            context=qid,
        )
    _compare_sequence(
        divergences,
        INTERLEAVE_ORDER,
        query,
        [
            (
                row["chunk_id"],
                row["expansion_term"],
                row["expansion_term_rank"],
                row["expansion_bm25_rank"],
            )
            for row in expected_hits
        ],
        [
            (
                row["chunk_id"],
                row["expansion_term"],
                row["expansion_term_rank"],
                row["expansion_bm25_rank"],
            )
            for row in actual_hits
        ],
        context=f"{qid}:interleave",
    )
    for position, (expected_hit, actual_hit) in enumerate(zip(expected_hits, actual_hits)):
        _add_float(
            divergences,
            INTERLEAVE_SCORES,
            query,
            expected_hit["score"],
            actual_hit["score"],
            context=f"{qid}:interleave[{position}]",
        )


def counts_by_item(divergences: list[dict]) -> dict[str, int]:
    counts: dict[str, int] = {}
    for divergence in divergences:
        counts[divergence["item"]] = counts.get(divergence["item"], 0) + 1
    return counts
