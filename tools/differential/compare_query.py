"""Compare the reference and port query surfaces item by item.

Both drivers produce the same record shape per query (see
`query_reference.query_record`).  This module compares:

* ids, order, counts and strings exactly;
* every float by its `f64` bit pattern (`struct.pack("<d")`), reporting the ULP
  distance when the bits differ;
* the expansion term list as a sequence (the reference sorts it by
  `(-score, UCA key)`, the port by its own copy of the same collation).

# Errors

An error is a `{"class", "detail"}` identity, where the class is the shared
vocabulary `sag2-bench dump` emits (`sqlite`, `missing_chunk`, …) and the
reference maps its exceptions onto (`error_identity`).  Two errors agree only
when both the class and the stable detail match; a port error with no matching
reference identity is always one `query.error` divergence, never agreement.  A
reference error that is not the documented `repair_names` refusal is
`query.reference_error` and fails the run.

# The documented refusal

`sag2.py:672 retrieve_expansion -> sag2.py:418 repair_names ->
sag2.py:411 replace` raises `KeyError` for a string alias whose
`str.casefold()` is not an alias key.  The refusal is anchored to that call
path plus a quoted-string key; any other reference-side `KeyError` (for
example the int-keyed one `_retrieve_snapshot` raises for a ranked id without a
chunk row) is a `query.reference_error`.  When the reference stops there, the
expansion term list it already produced is still compared, and the row records
which surfaces the reference never produced.

# Coverage

A run where an item only ever compared two empty sequences is vacuous.  Every
content-bearing item therefore records whether at least one comparison had
content; `Coverage.missing()` names the items that never did, and the harness
refuses such a run.  An item whose emptiness is itself the contract belongs in
`MAY_BE_EMPTY`.
"""

from __future__ import annotations

import copy
import struct
from collections import Counter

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
EXPANSION_COUNTS = "query.expansion.counts"
EXPANSION_FLOAT_ITEM = "query.expansion.floats"
TERM_META = "query.term.meta"
TERM_IDS = "query.term.rows.ids"
TERM_SCORES = "query.term.rows.scores"
INTERLEAVE_ORDER = "query.interleave.order"
INTERLEAVE_SCORES = "query.interleave.scores"

# The documented `repair_names` refusal's call path and its innermost frame.
REFUSAL_PATH = (
    "sag2.py:672:retrieve_expansion -> sag2.py:418:repair_names -> "
    "sag2.py:411:replace"
)
REFUSAL_FRAMES = (
    "sag2.py:672:retrieve_expansion",
    "sag2.py:418:repair_names",
    "sag2.py:411:replace",
)
REFUSAL_MECHANISM = (
    "reference `regex` V0 case folding matched an alias whose "
    "`str.casefold()` is not an alias key; `repair_names` raises KeyError "
    "(expand.rs `NamePattern` records the port's non-emulation)"
)
REFERENCE_COLLATION_MECHANISM = (
    "the reference's `pyuca` dependency is absent, so the driver installs the "
    "code-point `Collator` stub (`reference.py`); equal-score expansion terms "
    "are therefore ordered by code point instead of UCA 9.0.0.  The port uses "
    "the DUCET 9.0.0 table.  This differential does not evidence collation "
    "parity; Gate B's `sortkeys` fixtures do"
)
# The environment value `reference.py` reports for the code-point stub.
COLLATOR_STUB = "stub(code-point)"

# The record errors that make `_compare_record` / `_compare_expansion` return
# before they read `expansion_retrieve_error`, in the order the comparator
# visits them.  The port-error probe injects that field, so a record pair that
# stops at any of these stages never exercises the injection.
PROBE_STOP_STAGES = (
    ("expression", "expression_error"),
    ("terms", "terms_error"),
    ("hop0.retrieve", "retrieve_error"),
    ("expansion.terms", "expansion_terms_error"),
)

# The comparator's item names: 19 independent comparisons plus three length
# diagnostics (`query.hop0.count`, `query.expansion.count`,
# `query.interleave.count`) whose values the corresponding id/order sequences
# already compare.  `item` carries the aggregate name the summary counts.
TABLE_ITEMS = (
    "query.expression",
    "query.error",
    "query.reference_error",
    "query.reference_refusal",
    "query.reference_collation",
    "query.parameters",
    "query.frequency",
    "query.hop0.count",
    HOP0_IDS,
    HOP0_DOCUMENTS,
    HOP0_SCORES,
    "query.pruning.decision",
    "query.expansion.count",
    EXPANSION_TERMS,
    EXPANSION_COUNTS,
    EXPANSION_FLOAT_ITEM,
    TERM_META,
    TERM_IDS,
    TERM_SCORES,
    "query.interleave.count",
    INTERLEAVE_ORDER,
    INTERLEAVE_SCORES,
)

# Items whose emptiness must not be the whole evidence; `MAY_BE_EMPTY` is the
# exemption for an item whose emptiness is the contract (currently none).
COVERAGE_ITEMS = (
    "query.frequency",
    HOP0_IDS,
    HOP0_DOCUMENTS,
    HOP0_SCORES,
    EXPANSION_TERMS,
    EXPANSION_COUNTS,
    EXPANSION_FLOAT_ITEM,
    TERM_META,
    TERM_IDS,
    TERM_SCORES,
    INTERLEAVE_ORDER,
    INTERLEAVE_SCORES,
)
MAY_BE_EMPTY: frozenset[str] = frozenset()


class Coverage:
    """How many comparisons per item had content (and how many were empty)."""

    def __init__(self) -> None:
        self.content: dict[str, int] = {}
        self.empty: dict[str, int] = {}

    def record(self, item: str, has_content: bool) -> None:
        bucket = self.content if has_content else self.empty
        bucket[item] = bucket.get(item, 0) + 1

    def merge(self, other: "Coverage") -> None:
        for bucket, source in ((self.content, other.content), (self.empty, other.empty)):
            for item, count in source.items():
                bucket[item] = bucket.get(item, 0) + count

    def missing(self) -> dict[str, int]:
        """Items that never compared content, with their empty-comparison count."""
        return {
            item: self.empty.get(item, 0)
            for item in COVERAGE_ITEMS
            if item not in self.content and item not in MAY_BE_EMPTY
        }

    def as_dict(self) -> dict:
        return {
            "content": dict(sorted(self.content.items())),
            "empty": dict(sorted(self.empty.items())),
        }

    @classmethod
    def from_dict(cls, data: dict) -> "Coverage":
        coverage = cls()
        coverage.content = dict(data.get("content", {}))
        coverage.empty = dict(data.get("empty", {}))
        return coverage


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


def error_identity(error: dict | None) -> tuple[str, str] | None:
    """The comparable part of an error identity (`class`, stable detail)."""
    if not error:
        return None
    return (error.get("class", ""), error.get("detail", ""))


def error_text(error: dict | None) -> str:
    if not error:
        return "<no error>"
    return f"{error.get('class', '')}: {error.get('detail', '')}"


def is_documented_refusal(error: dict | None) -> bool:
    """Whether `error` is the anchored `repair_names` refusal.

    The exception type alone is not enough: the innermost frames must be the
    documented call path and the offending key must be a string.  An int-keyed
    `KeyError` from materialising a ranked id cannot pass.
    """
    if not error or error.get("class") != "key_error":
        return False
    detail = error.get("detail", "")
    if len(detail) < 2 or not (detail.startswith("'") and detail.endswith("'")):
        return False
    path = error.get("call_path") or []
    return list(path[-len(REFUSAL_FRAMES) :]) == list(REFUSAL_FRAMES)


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
    **extra,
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
    divergence.update(extra)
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


def _add_error(
    divergences: list[dict],
    item: str,
    query: str,
    context: str,
    expected: dict | None,
    actual: dict | None,
) -> None:
    _add(
        divergences,
        item,
        query,
        error_text(expected),
        error_text(actual),
        context=context,
    )


def _compare_sequence(
    divergences: list[dict],
    coverage: Coverage,
    item: str,
    query: str,
    expected: list,
    actual: list,
    context: str,
) -> None:
    coverage.record(item, bool(expected) or bool(actual))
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


def _errors_agree(expected: dict | None, actual: dict | None) -> bool:
    return (
        expected is not None
        and actual is not None
        and error_identity(expected) == error_identity(actual)
    )


def _one_sided_item(expected: dict | None, actual: dict | None) -> str:
    """The item for a disagreeing error pair.

    A failure only the reference raised is the reference's, not a port
    divergence: it is `query.reference_error`, which still fails the run.  Any
    pair involving a port error is the port's.
    """
    return (
        "query.reference_error"
        if expected is not None and actual is None
        else "query.error"
    )


def _collation_only(left: list[dict], right: list[dict]) -> bool:
    """Whether two expansion lists differ only in tie order.

    Requires the same length, the same score at every position, the same term
    multiset, and identical values for every term.  With the reference sorted by
    a substituted collator, that is exactly the shape a collation difference
    produces; any value difference keeps the ordinary port-side divergence.
    """
    if len(left) != len(right):
        return False
    if [entry["term"] for entry in left] == [entry["term"] for entry in right]:
        return False
    if any(
        float_bits(expected["score"]) != float_bits(actual["score"])
        for expected, actual in zip(left, right)
    ):
        return False
    left_by_term = {entry["term"]: entry for entry in left}
    right_by_term = {entry["term"]: entry for entry in right}
    if set(left_by_term) != set(right_by_term):
        return False
    for term, expected in left_by_term.items():
        actual = right_by_term[term]
        if any(expected[field] != actual[field] for field in EXPANSION_EXACT):
            return False
        if any(
            float_bits(expected[field]) != float_bits(actual[field])
            for field in EXPANSION_FLOATS
        ):
            return False
    return True


def compare_parameters(
    meta: dict[str, str], environment: dict, limit: int, max_hops: int
) -> list[dict]:
    """Driver parameters against the dump's `#` header (the authoritative one)."""
    divergences: list[dict] = []
    expected = {
        "limit": str(limit),
        "max_hops": str(max_hops),
        "seed_k": str(environment["seed_k"]),
        "expansion_term_limit": str(environment["expansion_term_limit"]),
    }
    for key, value in expected.items():
        actual = meta.get(key)
        if actual != value:
            _add(
                divergences,
                "query.parameters",
                "<parameters>",
                value,
                actual,
                context=key,
            )
    return divergences


def compare(
    reference: dict, port: dict, reference_collator: str | None = None
) -> tuple[list[dict], Coverage]:
    """Every divergence between the two query surfaces, in a stable order.

    `reference_collator` is the reference environment's collator label; only the
    code-point stub permits a tie-order difference to be recorded as the
    reference-side substitution it is.
    """
    divergences: list[dict] = []
    coverage = Coverage()
    collator_is_stub = reference_collator == COLLATOR_STUB
    for qid, expected in reference.items():
        if qid not in port:
            _add(
                divergences,
                "query.missing",
                expected["query"],
                "present",
                "<missing>",
                context=qid,
            )
            continue
        _compare_record(
            divergences, coverage, qid, expected, port[qid], collator_is_stub
        )
    for qid, actual in port.items():
        if qid not in reference:
            _add(
                divergences,
                "query.unexpected",
                actual["query"],
                "<missing>",
                "present",
                context=qid,
            )
    return divergences, coverage


def split_reference_side(divergences: list[dict]) -> tuple[list[dict], list[dict]]:
    """Split port-side divergences from recorded reference-side refusals."""
    port = [item for item in divergences if not item.get("reference_side")]
    reference = [item for item in divergences if item.get("reference_side")]
    return port, reference


def _compare_record(
    divergences: list[dict],
    coverage: Coverage,
    qid: str,
    expected: dict,
    actual: dict,
    collator_is_stub: bool,
) -> None:
    query = expected["query"] or actual["query"]

    if expected["expression_error"] or actual["expression_error"]:
        if not _errors_agree(expected["expression_error"], actual["expression_error"]):
            _add_error(
                divergences,
                _one_sided_item(expected["expression_error"], actual["expression_error"]),
                query,
                qid,
                expected["expression_error"],
                actual["expression_error"],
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

    if expected["terms_error"] or actual["terms_error"]:
        if not _errors_agree(expected["terms_error"], actual["terms_error"]):
            _add_error(
                divergences,
                _one_sided_item(expected["terms_error"], actual["terms_error"]),
                query,
                f"{qid}:terms",
                expected["terms_error"],
                actual["terms_error"],
            )
        return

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
    coverage.record(
        "query.frequency",
        bool(expected["frequency"]) or bool(actual["frequency"]),
    )
    for term in sorted(
        set(expected["frequency_errors"]) | set(actual["frequency_errors"])
    ):
        left_error = expected["frequency_errors"].get(term)
        right_error = actual["frequency_errors"].get(term)
        if left_error is None and right_error is None:
            continue
        if _errors_agree(left_error, right_error):
            continue
        item = _one_sided_item(left_error, right_error)
        _add_error(
            divergences,
            item,
            query,
            f"{qid}:frequency:{term}",
            left_error,
            right_error,
        )

    if expected["retrieve_error"] or actual["retrieve_error"]:
        if not _errors_agree(expected["retrieve_error"], actual["retrieve_error"]):
            _add_error(
                divergences,
                _one_sided_item(expected["retrieve_error"], actual["retrieve_error"]),
                query,
                f"{qid}:retrieve",
                expected["retrieve_error"],
                actual["retrieve_error"],
            )
        return

    _compare_hop0(divergences, coverage, qid, query, expected, actual)
    _compare_expansion(
        divergences, coverage, qid, query, expected, actual, collator_is_stub
    )


def _compare_hop0(
    divergences: list[dict],
    coverage: Coverage,
    qid: str,
    query: str,
    expected: dict,
    actual: dict,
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
        coverage,
        HOP0_IDS,
        query,
        [row["chunk_id"] for row in left],
        [row["chunk_id"] for row in right],
        context=f"{qid}:hop0",
    )
    _compare_sequence(
        divergences,
        coverage,
        HOP0_DOCUMENTS,
        query,
        [row["document_id"] for row in left],
        [row["document_id"] for row in right],
        context=f"{qid}:hop0",
    )
    coverage.record(HOP0_SCORES, bool(left) or bool(right))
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
    elif expected_pruning["decision"] != actual_pruning["decision"]:
        _add(
            divergences,
            "query.pruning.decision",
            query,
            expected_pruning["decision"],
            actual_pruning["decision"],
            context=qid,
        )


def _compare_expansion(
    divergences: list[dict],
    coverage: Coverage,
    qid: str,
    query: str,
    expected: dict,
    actual: dict,
    collator_is_stub: bool,
) -> None:
    left_terms_error = expected["expansion_terms_error"]
    right_terms_error = actual["expansion_terms_error"]
    if left_terms_error or right_terms_error:
        if not _errors_agree(left_terms_error, right_terms_error):
            item = _one_sided_item(left_terms_error, right_terms_error)
            _add_error(
                divergences,
                item,
                query,
                f"{qid}:expansion.terms",
                left_terms_error,
                right_terms_error,
            )
        return

    # Both sides produced the term list.  Compare it even when the reference's
    # later `retrieve_expansion` refused: that refusal did not invalidate the
    # records already returned.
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
    left_order = [entry["term"] for entry in left]
    right_order = [entry["term"] for entry in right]
    if left_order == right_order:
        coverage.record(EXPANSION_TERMS, bool(left) or bool(right))
    elif collator_is_stub and _collation_only(left, right):
        # The reference sorted with the code-point stub because pyuca is
        # absent; the terms and every per-term value agree, and only the
        # order within exact-score ties differs.  Record it as the
        # reference-side substitution it is — this differential does not
        # evidence UCA parity (Gate B's `sortkeys` does).
        tie_scores = sorted(
            {
                entry["score"]
                for entry in left
                if sum(1 for other in left if other["score"] == entry["score"]) > 1
            }
        )
        coverage.record(EXPANSION_TERMS, bool(left) or bool(right))
        _add(
            divergences,
            "query.reference_collation",
            query,
            left_order,
            right_order,
            context=f"{qid}:expansion",
            reference_side=True,
            mechanism=REFERENCE_COLLATION_MECHANISM,
            tie_scores=[repr(score) for score in tie_scores],
            anchor="golden/manifest.json pyuca 9.0.0; Gate B sortkeys",
        )
    else:
        _compare_sequence(
            divergences,
            coverage,
            EXPANSION_TERMS,
            query,
            left_order,
            right_order,
            context=f"{qid}:expansion",
        )

    # Values are compared per term, not per position: the sequence order is its
    # own item, so a pure reordering cannot masquerade as a value difference.
    left_by_term = {entry["term"]: entry for entry in left}
    right_by_term = {entry["term"]: entry for entry in right}
    coverage.record(EXPANSION_COUNTS, bool(left) or bool(right))
    coverage.record(EXPANSION_FLOAT_ITEM, bool(left) or bool(right))
    for term in sorted(set(left_by_term) | set(right_by_term)):
        expected_term = left_by_term.get(term)
        actual_term = right_by_term.get(term)
        if expected_term is None or actual_term is None:
            _add(
                divergences,
                EXPANSION_COUNTS,
                query,
                expected_term is not None,
                actual_term is not None,
                context=f"{qid}:expansion[{term!r}]",
            )
            continue
        for field in EXPANSION_EXACT:
            if expected_term[field] != actual_term[field]:
                _add(
                    divergences,
                    EXPANSION_COUNTS,
                    query,
                    expected_term[field],
                    actual_term[field],
                    context=f"{qid}:expansion[{term!r}].{field}",
                )
        for field in EXPANSION_FLOATS:
            _add_float(
                divergences,
                EXPANSION_FLOAT_ITEM,
                query,
                expected_term[field],
                actual_term[field],
                context=f"{qid}:expansion[{term!r}].{field}",
            )

    left_retrieve_error = expected["expansion_retrieve_error"]
    right_retrieve_error = actual["expansion_retrieve_error"]
    if left_retrieve_error and is_documented_refusal(left_retrieve_error):
        _add(
            divergences,
            "query.reference_refusal",
            query,
            error_text(left_retrieve_error),
            "<port result>",
            context=f"{qid}:expansion.retrieve",
            reference_side=True,
            mechanism=REFUSAL_MECHANISM,
            anchor=REFUSAL_PATH,
            stopped_at="retrieve_expansion",
            compared=["expansion"],
            skipped=["terms", "interleave"],
            refusal=left_retrieve_error,
        )
        if right_retrieve_error:
            _add_error(
                divergences,
                "query.error",
                query,
                f"{qid}:expansion.retrieve",
                left_retrieve_error,
                right_retrieve_error,
            )
        return
    if left_retrieve_error or right_retrieve_error:
        if not _errors_agree(left_retrieve_error, right_retrieve_error):
            item = _one_sided_item(left_retrieve_error, right_retrieve_error)
            _add_error(
                divergences,
                item,
                query,
                f"{qid}:expansion.retrieve",
                left_retrieve_error,
                right_retrieve_error,
            )
        return

    expected_terms, actual_terms = expected["terms"], actual["terms"]
    if len(expected_terms) != len(actual_terms):
        _add(
            divergences,
            TERM_META,
            query,
            len(expected_terms),
            len(actual_terms),
            context=f"{qid}:terms.count",
        )
    coverage.record(TERM_META, bool(expected_terms) or bool(actual_terms))
    has_rows = any(query["rows"] for query in expected_terms) or any(
        query["rows"] for query in actual_terms
    )
    coverage.record(TERM_IDS, has_rows)
    coverage.record(TERM_SCORES, has_rows)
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
                    TERM_META,
                    query,
                    expected_query[field],
                    actual_query[field],
                    context=f"{qid}:term[{position}].{field}",
                )
        left_error = expected_query["error"]
        right_error = actual_query["error"]
        if left_error or right_error:
            if not _errors_agree(left_error, right_error):
                item = _one_sided_item(left_error, right_error)
                _add_error(
                    divergences,
                    item,
                    query,
                    f"{qid}:term[{position}].error",
                    left_error,
                    right_error,
                )
            continue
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
            coverage,
            TERM_IDS,
            query,
            [row["chunk_id"] for row in expected_rows],
            [row["chunk_id"] for row in actual_rows],
            context=f"{qid}:term[{position}]",
        )
        for rank, (expected_row, actual_row) in enumerate(
            zip(expected_rows, actual_rows)
        ):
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
        coverage,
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
    coverage.record(INTERLEAVE_SCORES, bool(expected_hits) or bool(actual_hits))
    for position, (expected_hit, actual_hit) in enumerate(
        zip(expected_hits, actual_hits)
    ):
        _add_float(
            divergences,
            INTERLEAVE_SCORES,
            query,
            expected_hit["score"],
            actual_hit["score"],
            context=f"{qid}:interleave[{position}]",
        )


def _probe_stop(expected: dict, actual: dict) -> tuple[str, str, list[str]] | None:
    """The first stage that returns before the probe's injected field.

    Both records are checked: the comparator returns as soon as *either* side
    carries the stage's error, so a reference-side error blocks the injection
    exactly like a port-side one.
    """
    for stage, field in PROBE_STOP_STAGES:
        sides = [
            side
            for side, record in (("port", actual), ("reference", expected))
            if record[field]
        ]
        if sides:
            return stage, field, sides
    return None


def probe_port_error(
    reference: dict, port: dict, reference_collator: str | None = None
) -> dict:
    """Inject a port error on the documented refusal; it must add one divergence.

    The refused query is exactly the shape where a port error used to be read
    as agreement: the reference failed at `retrieve_expansion` while the port
    succeeded.  The probe mutates a copy of the port record and re-runs the
    comparator on the same records, so its evidence is the comparator's own
    result on this run.  The check is a **delta** against the unmutated run's
    items: the injection may add exactly one `query.error` and change nothing
    else.  A run that already diverges elsewhere (that is what this harness
    exists to report) therefore keeps its diagnostics instead of aborting.

    An error at an earlier stage on either record would stop the comparator
    before it reads the injected field, leaving the delta empty.  That premise
    is checked first and reported as blocked with the stage named; the delta
    assertion stays reserved for an injection the comparator did read.
    """
    for qid, expected in reference.items():
        refusal = expected["expansion_retrieve_error"]
        if not is_documented_refusal(refusal):
            continue
        if qid not in port:
            return {
                "ran": False,
                "blocked": True,
                "reason": f"the refused query {qid} has no port record to mutate",
            }
        stop = _probe_stop(expected, port[qid])
        if stop is not None:
            stage, field, sides = stop
            return {
                "ran": False,
                "blocked": True,
                "stage": stage,
                "reason": (
                    f"the refused query {qid} stops on the "
                    f"{' and '.join(sides)} side at {stage} ({field}) before "
                    "the injected expansion-retrieve error is read"
                ),
            }
        if port[qid]["expansion_retrieve_error"] is not None:
            return {
                "ran": False,
                "blocked": True,
                "stage": "expansion.retrieve",
                "reason": f"the port already errors on the refused query {qid}",
            }
        mutated = copy.deepcopy(port)
        mutated[qid]["expansion_retrieve_error"] = {
            "class": "injected_probe",
            "detail": "probe: port error injected on the refused query",
        }
        baseline, _ = compare(reference, port, reference_collator)
        baseline_port, baseline_reference = split_reference_side(baseline)
        divergences, _ = compare(reference, mutated, reference_collator)
        port_side, reference_side = split_reference_side(divergences)
        baseline_items = Counter(divergence["item"] for divergence in baseline_port)
        mutated_items = Counter(divergence["item"] for divergence in port_side)
        added = mutated_items - baseline_items
        removed = baseline_items - mutated_items
        reference_delta = Counter(
            divergence["item"] for divergence in reference_side
        ) - Counter(divergence["item"] for divergence in baseline_reference)
        if added != Counter({"query.error": 1}) or removed or reference_delta:
            raise AssertionError(
                "port-error probe must add exactly one `query.error` divergence "
                "and change nothing else; got "
                f"added={dict(added)}, removed={dict(removed)}, "
                f"reference_change={dict(reference_delta)}"
            )
        refusals = [
            divergence
            for divergence in reference_side
            if divergence["item"] == "query.reference_refusal"
        ]
        if not refusals:
            raise AssertionError(
                "port-error probe lost the reference refusal row; "
                f"reference_side={[d['item'] for d in reference_side]}"
            )
        return {
            "ran": True,
            "qid": qid,
            "query": expected["query"],
            "baseline_port_divergences": len(baseline_port),
            "port_divergences": len(port_side),
            "items": sorted(mutated_items),
            "added": {"query.error": 1},
            "item": "query.error",
            "reference_refusal_recorded": True,
            "anchor": REFUSAL_PATH,
        }
    return {
        "ran": False,
        "reason": "no documented reference refusal in this corpus",
    }


def counts_by_item(divergences: list[dict]) -> dict[str, int]:
    counts: dict[str, int] = {}
    for divergence in divergences:
        counts[divergence["item"]] = counts.get(divergence["item"], 0) + 1
    return counts
