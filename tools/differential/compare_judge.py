"""Compare the reference and port judge-loop surfaces item by item.

Both drivers produce the same record shape per query (see
`judge_reference._record` and `judge_port.parse`).  This module compares:

* `baseline` chunk ids and document ids, in order;
* the final `candidates`: rank order, chunk ids, document ids, hops, and
  `jev_score` / `fusion_score` / `previous_jev_score` by `f64` bits;
* the judge's own input, per round: `judge.pool.ids` (the ordered pool),
  `judge.pool.values` (the `jev_score` each pooled id carried, `null` before a
  round scored it, so a duplicate-replace choice is observable) and
  `judge.evidence.records` (id, title, score and the hop-2
  `previous_jev_score` attach, which never reaches a final candidate).  A
  `judge.pool.values` comparison is content-bearing only when a carried round
  (round >= 1) holds a non-null value: round 0 is the pre-judge pool, so its
  list is not evidence that a carried value was ever compared;
* every `RetrievalTrace` field and every `JudgeTrace` field, by value: ids,
  counts, ranks and strings exact; numbers by the `f64` bits of their value
  (the reference's record can carry a Python `int` where the port carries
  `f64`; see `_first_difference`);
* `usage` (`requests`, `judgments`, `input_tokens`, `output_tokens`, batch
  count), the `algorithm` string, and the corpus fingerprint premise.

An `error` row is compared by identity (`class`, stable detail), never by
agreement: a port error is one `judge.error` divergence unless both sides failed
with the same identity, and a reference-only failure is `judge.reference_error`
and also fails the run.

A run where an item only ever compared two empty lists is vacuous, so
`Coverage` counts content-bearing comparisons and the harness refuses a run
whose coverage is empty.
"""

from __future__ import annotations

from compare_query import COLLATOR_STUB, float_bits, ulp_distance

BASELINE_COUNT = "judge.baseline.count"
BASELINE_IDS = "judge.baseline.ids"
BASELINE_DOCUMENTS = "judge.baseline.document_ids"
CANDIDATE_COUNT = "judge.candidates.count"
CANDIDATE_IDS = "judge.candidates.ids"
CANDIDATE_DOCUMENTS = "judge.candidates.document_ids"
CANDIDATE_HOPS = "judge.candidates.hops"
CANDIDATE_JEV = "judge.candidates.jev_scores"
CANDIDATE_FUSION = "judge.candidates.fusion_scores"
CANDIDATE_PREVIOUS = "judge.candidates.previous_jev_scores"
POOL_IDS = "judge.pool.ids"
POOL_VALUES = "judge.pool.values"
EVIDENCE_RECORDS = "judge.evidence.records"
PAYLOAD_COUNT = "judge.payload.count"
PAYLOAD_STATE = "judge.payload.state"
PAYLOAD_STATE_SHA256 = "judge.payload.state_sha256"
PAYLOAD_QUESTIONS = "judge.payload.questions"
PAYLOAD_HEADING = "judge.payload.heading"
TRACE_COUNT = "judge.trace.count"
TRACE_ORDER = "judge.trace.order"
USAGE = "judge.usage"
ALGORITHM = "judge.algorithm"
ERROR = "judge.error"
REFERENCE_ERROR = "judge.reference_error"
PARAMETERS = "judge.parameters"
FINGERPRINT = "judge.corpus_fingerprint"
REFERENCE_COLLATION = "judge.reference_collation"
MISSING = "judge.missing"
UNEXPECTED = "judge.unexpected"

#: The `term_scores` entry's fields, split by comparison kind.  `name` is only
#: present on a name-phrase term (`sag2.py:659`); a missing key and a `null`
#: both read as `None` here, so the key's presence is not part of the contract.
TERM_EXACT = (
    "term",
    "term_frequency",
    "document_frequency",
    "seed_document_id",
    "kind",
    "name",
)
TERM_FLOATS = (
    "score",
    "unweighted_score",
    "seed_weight",
    "seed_jev_score",
    "query_context_score",
)

#: The same wording the query stage uses for its reference-side substitution.
REFERENCE_COLLATION_MECHANISM = (
    "the reference's `pyuca` dependency is absent, so its driver installs the "
    "code-point `Collator` stub; expansion terms with equal scores are ordered "
    "by code point instead of UCA 9.0.0, while the port uses the DUCET 9.0.0 "
    "table.  A differing tie run is accepted only when the reference's terms "
    "are the code-point-sorted prefix of the run's union (what the stub must "
    "select, including at the `expansion_term_limit` cutoff); a substitution "
    "the stub could not have made stays a port divergence.  This differential "
    "does not evidence collation parity; Gate B's `sortkeys` fixtures do"
)

#: The `RetrievalTrace` fields, in the reference record's order.  The
#: comparison itself is driven by the keys each record carries, so a field the
#: dump starts emitting is compared even before it is listed here; this tuple
#: only fixes the per-item table's shape.
RETRIEVAL_FIELDS = (
    "stage",
    "hop",
    "count",
    "candidate_document_ids",
    "candidate_ids",
    "terms",
    "term_scores",
    "expansion_queries",
)
#: The `JudgeTrace` fields, in the reference record's order (same note as
#: [`RETRIEVAL_FIELDS`]).
JUDGE_FIELDS = (
    "hop",
    "count",
    "carried_seed_count",
    "protected_bm25_count",
    "evidence_ids",
    "scores",
    "batches",
)


def retrieval_item(field: str) -> str:
    return f"judge.trace.retrieval.{field}"


def judge_item(field: str) -> str:
    return f"judge.trace.judge.{field}"


#: One row per comparison; the summary counts these names.
TABLE_ITEMS = (
    MISSING,
    UNEXPECTED,
    FINGERPRINT,
    PARAMETERS,
    ERROR,
    REFERENCE_ERROR,
    ALGORITHM,
    BASELINE_COUNT,
    BASELINE_IDS,
    BASELINE_DOCUMENTS,
    CANDIDATE_COUNT,
    CANDIDATE_IDS,
    CANDIDATE_DOCUMENTS,
    CANDIDATE_HOPS,
    CANDIDATE_JEV,
    CANDIDATE_FUSION,
    CANDIDATE_PREVIOUS,
    POOL_IDS,
    POOL_VALUES,
    EVIDENCE_RECORDS,
    PAYLOAD_COUNT,
    PAYLOAD_STATE,
    PAYLOAD_STATE_SHA256,
    PAYLOAD_QUESTIONS,
    PAYLOAD_HEADING,
    TRACE_COUNT,
    TRACE_ORDER,
    USAGE,
    REFERENCE_COLLATION,
) + tuple(retrieval_item(field) for field in RETRIEVAL_FIELDS) + tuple(
    judge_item(field) for field in JUDGE_FIELDS
)

#: Items whose emptiness must not be the whole evidence.  `terms` and
#: `expansion_queries` are empty on every hop-0 retrieval, so a run over
#: `max_hops = 0` only exempts them (`Coverage.missing` takes the exemption).
#: `evidence.records` counts as content only when a compared entry carries a
#: non-null `previous_jev_score`, i.e. when the hop-2 attach was exercised; a
#: run without `max_hops 2` exempts it.
#:
#: `judge.pool.values` counts as content only when a carried round (index >= 1)
#: holds a non-null value, the same rule as `evidence.records`: round 0 is the
#: pre-judge pool and hop 0 is never scored, so neither `[None] * n` nor a
#: round-0 value a shared change started stamping is a carried value that could
#: hide a duplicate-replace regression.  It is not exempted — a run that never
#: reaches hop 1 has nothing to compare here and the vacuity guard refuses it.
#:
#: `judge.candidates.previous_jev_scores` is deliberately *not* tracked: every
#: final candidate is a post-judge object, so the field is `null` on both sides
#: by construction.  The attach is compared where it exists — in
#: `judge.evidence.records` — and an all-null list is not evidence.
COVERAGE_ITEMS = (
    BASELINE_IDS,
    BASELINE_DOCUMENTS,
    CANDIDATE_IDS,
    CANDIDATE_DOCUMENTS,
    CANDIDATE_HOPS,
    CANDIDATE_JEV,
    CANDIDATE_FUSION,
    POOL_IDS,
    POOL_VALUES,
    EVIDENCE_RECORDS,
    retrieval_item("candidate_ids"),
    retrieval_item("candidate_document_ids"),
    retrieval_item("terms"),
    retrieval_item("term_scores"),
    retrieval_item("expansion_queries"),
    judge_item("evidence_ids"),
    judge_item("scores"),
)

#: A field a record does not carry; compared as a value, never as `None`.
MISSING_VALUE = object()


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

    def missing(self, exempt=frozenset()) -> dict[str, int]:
        """Items that never compared content, with their empty-comparison count."""
        return {
            item: self.empty.get(item, 0)
            for item in COVERAGE_ITEMS
            if item not in self.content and item not in exempt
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


def _display(value) -> str:
    if value is MISSING_VALUE:
        return "<missing>"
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
    anchor: str | None = None,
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
    if anchor is not None:
        divergence["anchor"] = anchor
    divergence.update(extra)
    divergences.append(divergence)


def _is_number(value) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _first_difference(expected, actual, path: str = ""):
    """The first differing leaf, as `(path, expected, actual, ulp)`.

    Dicts compare by key set then key order, lists by length then element.  Two
    integers compare exactly (an id above 2^53 must not collapse into a double,
    and an exact integer difference has no ULP distance).  Any other numeric
    pair compares by the `f64` bits of its value: the reference's trace can
    carry a Python `int` where the port carries `f64` (its `max(0, 0.0)`
    returns the int literal `0` for a zero `query_context_score`,
    `sag2.py:641`), and both sides mean the same number.  A value that differs
    by one ULP still differs by bits.  Any other type mismatch (a string where
    a number belongs, a missing key) is a difference in its own right, not a
    coercion.
    """
    if expected is MISSING_VALUE or actual is MISSING_VALUE:
        return (path, expected, actual, None)
    if isinstance(expected, dict) and isinstance(actual, dict):
        for key in expected:
            if key not in actual:
                return (f"{path}.{key}", expected[key], MISSING_VALUE, None)
            difference = _first_difference(expected[key], actual[key], f"{path}.{key}")
            if difference is not None:
                return difference
        for key in actual:
            if key not in expected:
                return (f"{path}.{key}", MISSING_VALUE, actual[key], None)
        return None
    if isinstance(expected, list) and isinstance(actual, list):
        if len(expected) != len(actual):
            return (f"{path}.length", len(expected), len(actual), None)
        for position, (left, right) in enumerate(zip(expected, actual)):
            difference = _first_difference(left, right, f"{path}[{position}]")
            if difference is not None:
                return difference
        return None
    if (
        isinstance(expected, int)
        and isinstance(actual, int)
        and not isinstance(expected, bool)
        and not isinstance(actual, bool)
    ):
        # Ids and counts compare exactly.  Routing them through `f64` would map
        # two distinct integers above 2^53 onto one double and report a
        # meaningless ULP distance on a swap.
        if expected == actual:
            return None
        return (path, expected, actual, None)
    if _is_number(expected) and _is_number(actual):
        if float_bits(float(expected)) != float_bits(float(actual)):
            return (
                path,
                expected,
                actual,
                ulp_distance(float(expected), float(actual)),
            )
        return None
    if type(expected) is not type(actual):
        return (path, expected, actual, None)
    if expected != actual:
        return (path, expected, actual, None)
    return None


def _compare(
    divergences: list[dict],
    coverage: Coverage,
    item: str,
    query: str,
    expected,
    actual,
    context: str,
    content: bool | None = None,
) -> None:
    """Compare one item, recording whether it carried content.

    `content` overrides the default "either side is non-empty" rule for an item
    whose emptiness is not its evidence (an all-null list is non-empty but says
    nothing about the value the item exists to compare).
    """
    if item in COVERAGE_ITEMS:
        coverage.record(
            item, (bool(expected) or bool(actual)) if content is None else content
        )
    difference = _first_difference(expected, actual)
    if difference is None:
        return
    path, left, right, ulp = difference
    _add(divergences, item, query, left, right, context=f"{context}{path}", ulp=ulp)


def _error_identity(error: dict | None) -> tuple[str, str] | None:
    if not error:
        return None
    return (error.get("class", ""), error.get("detail", ""))


def _error_text(error: dict | None) -> str:
    if not error:
        return "<no error>"
    return f"{error.get('class', '')}: {error.get('detail', '')}"


def compare_parameters(meta: dict, expected: dict) -> list[dict]:
    """The dump's `#` header against the parameters the driver requested."""
    divergences: list[dict] = []
    for key, value in expected.items():
        actual = meta.get(key)
        if actual != str(value):
            _add(divergences, PARAMETERS, "<parameters>", str(value), actual, context=key)
    return divergences


def fingerprint_divergences(expected: str, actual: str | None, side: str) -> list[dict]:
    """The corpus-fingerprint premise: both indexes must certify one corpus."""
    if actual == expected:
        return []
    return [
        {
            "item": FINGERPRINT,
            "family": FINGERPRINT,
            "query": "<corpus>",
            "context": side,
            "expected": expected,
            "actual": actual if actual is not None else "<missing>",
        }
    ]


def compare(
    reference: dict, port: dict, reference_collator: str | None = None
) -> tuple[list[dict], Coverage]:
    """Every divergence between the two judge-loop surfaces, in a stable order.

    `reference_collator` is the reference driver's collator label; only the
    code-point stub permits a tie-order difference in an expansion term list to
    be recorded as the reference-side substitution it is.
    """
    divergences: list[dict] = []
    coverage = Coverage()
    for qid, expected in reference.items():
        if qid not in port:
            _add(
                divergences,
                MISSING,
                expected["query"],
                "present",
                "<missing>",
                context=qid,
            )
            continue
        _compare_record(
            divergences, coverage, qid, expected, port[qid], reference_collator
        )
    for qid, actual in port.items():
        if qid not in reference:
            _add(
                divergences,
                UNEXPECTED,
                actual["query"],
                "<missing>",
                "present",
                context=qid,
            )
    return divergences, coverage


def _compare_record(
    divergences: list[dict],
    coverage: Coverage,
    qid: str,
    expected: dict,
    actual: dict,
    reference_collator: str | None,
) -> None:
    query = expected["query"] or actual["query"]

    if expected["error"] or actual["error"]:
        if _error_identity(expected["error"]) != _error_identity(actual["error"]):
            item = (
                REFERENCE_ERROR
                if expected["error"] is not None and actual["error"] is None
                else ERROR
            )
            _add(
                divergences,
                item,
                query,
                _error_text(expected["error"]),
                _error_text(actual["error"]),
                context=qid,
            )
        return

    _compare(
        divergences,
        coverage,
        BASELINE_COUNT,
        query,
        len(expected["baseline"]),
        len(actual["baseline"]),
        f"{qid} baseline",
    )
    _compare(
        divergences,
        coverage,
        BASELINE_IDS,
        query,
        [entry["id"] for entry in expected["baseline"]],
        [entry["id"] for entry in actual["baseline"]],
        f"{qid} baseline",
    )
    _compare(
        divergences,
        coverage,
        BASELINE_DOCUMENTS,
        query,
        [entry["document_id"] for entry in expected["baseline"]],
        [entry["document_id"] for entry in actual["baseline"]],
        f"{qid} baseline",
    )

    _compare(
        divergences,
        coverage,
        CANDIDATE_COUNT,
        query,
        len(expected["candidates"]),
        len(actual["candidates"]),
        f"{qid} candidates",
    )
    for item, field in (
        (CANDIDATE_IDS, "id"),
        (CANDIDATE_DOCUMENTS, "document_id"),
        (CANDIDATE_HOPS, "hop"),
        (CANDIDATE_JEV, "jev_score"),
        (CANDIDATE_FUSION, "fusion_score"),
        (CANDIDATE_PREVIOUS, "previous_jev_score"),
    ):
        _compare(
            divergences,
            coverage,
            item,
            query,
            [candidate[field] for candidate in expected["candidates"]],
            [candidate[field] for candidate in actual["candidates"]],
            f"{qid} candidates.{field}",
        )

    _compare(
        divergences,
        coverage,
        POOL_IDS,
        query,
        expected["pool_ids"],
        actual["pool_ids"],
        f"{qid} pool.ids",
    )
    _compare(
        divergences,
        coverage,
        POOL_VALUES,
        query,
        expected["pool_values"],
        actual["pool_values"],
        f"{qid} pool.values",
        content=_pool_has_carried_value(expected["pool_values"])
        or _pool_has_carried_value(actual["pool_values"]),
    )
    _compare_evidence(
        divergences,
        coverage,
        query,
        expected["evidence"],
        actual["evidence"],
        f"{qid} evidence",
    )
    _compare_payloads(
        divergences,
        coverage,
        query,
        qid,
        expected.get("payloads") or [],
        actual.get("payloads") or [],
    )

    _compare_trace(
        divergences,
        coverage,
        query,
        expected["trace"],
        actual["trace"],
        qid,
        reference_collator,
    )

    for field in ("requests", "judgments", "input_tokens", "output_tokens", "batches"):
        _compare(
            divergences,
            coverage,
            USAGE,
            query,
            expected["usage"][field],
            actual["usage"][field],
            f"{qid} usage.{field}",
        )
    _compare(
        divergences,
        coverage,
        ALGORITHM,
        query,
        expected["algorithm"],
        actual["algorithm"],
        qid,
    )


def _pool_has_carried_value(rounds) -> bool:
    """Whether a pooled id was judged carrying a `jev_score` from an earlier round.

    Round 0 is handed over before any judge pass, so it is all `null` by
    design; hop 0 is never scored.  From round 1 on, carried seeds arrive with
    the score a previous round wrote, and a difference there is the
    duplicate-replace / carry regression this item exists to catch.  A non-null
    value in round 0 — a hop-0 pool some shared change started stamping — is
    not a carried value and must not claim content on its own.
    """
    if not isinstance(rounds, list):
        return False
    return any(
        isinstance(values, list) and any(value is not None for value in values)
        for values in rounds[1:]
    )


def _evidence_has_previous(rounds) -> bool:
    """Whether any evidence entry carries the hop-2 `previous_jev_score`."""
    if not isinstance(rounds, list):
        return False
    return any(
        isinstance(evidence, list)
        and any(
            isinstance(record, dict) and record.get("previous_jev_score") is not None
            for record in evidence
        )
        for evidence in rounds
    )


def _excerpt(text: str, offset: int, before: int = 40, after: int = 60) -> str:
    """A short window around `offset`, marked at both cut ends."""
    start = max(0, offset - before)
    end = min(len(text), offset + after)
    return (
        ("…" if start else "")
        + text[start:end]
        + ("…" if end < len(text) else "")
    )


def _text_difference(expected: str, actual: str) -> tuple[int, str, str]:
    """The first differing byte offset and both windows around it.

    The offset is a **UTF-8 byte offset** into the state string, matching the
    `payload["state"]` bytes the wire carries (and the sha256 over them).  It
    is computed by advancing over the common character prefix, so it is the
    byte position where the first differing *character* starts: when two
    characters share leading UTF-8 bytes (`😀`/`🚀`) the reported offset points
    at that character, not at the first differing byte inside it.  The windows
    are built from character indices because slicing bytes would cut a
    multi-byte character.
    """
    limit = min(len(expected), len(actual))
    index = 0
    while index < limit and expected[index] == actual[index]:
        index += 1
    offset = len(expected[:index].encode("utf-8"))
    return offset, _excerpt(expected, index), _excerpt(actual, index)


def _compare_payloads(
    divergences: list[dict],
    coverage: Coverage,
    query: str,
    qid: str,
    expected: list[dict],
    actual: list[dict],
) -> None:
    """Compare each hop's payload: state bytes, its sha256, the questions.

    `state` and `questions` are compared as exact strings, so key order,
    every escape and every float spelling are part of the contract; a
    difference reports the first differing offset with both windows.
    `heading` is compared separately so a `candidate_heading` regression names
    the field instead of only a byte offset.  The recorded `batches` are not
    compared: batch boundaries are a documented non-goal
    (`plans/context-parity.md` §2).
    """
    _compare(
        divergences,
        coverage,
        PAYLOAD_COUNT,
        query,
        len(expected),
        len(actual),
        f"{qid} payloads",
    )
    for hop in range(min(len(expected), len(actual))):
        left, right = expected[hop], actual[hop]
        for item, field in (
            (PAYLOAD_STATE, "state"),
            (PAYLOAD_STATE_SHA256, "state_sha256"),
            (PAYLOAD_QUESTIONS, "questions"),
        ):
            expected_text = left.get(field)
            actual_text = right.get(field)
            if not isinstance(expected_text, str) or not isinstance(actual_text, str):
                _compare(
                    divergences,
                    coverage,
                    item,
                    query,
                    expected_text,
                    actual_text,
                    f"{qid} payload[{hop}].{field}",
                )
                continue
            if expected_text == actual_text:
                continue
            offset, left_window, right_window = _text_difference(
                expected_text, actual_text
            )
            _add(
                divergences,
                item,
                query,
                left_window,
                right_window,
                context=f"{qid} payload[{hop}].{field} offset {offset}",
                offset=offset,
            )
        _compare(
            divergences,
            coverage,
            PAYLOAD_HEADING,
            query,
            left.get("heading"),
            right.get("heading"),
            f"{qid} payload[{hop}].heading",
        )


def _compare_evidence(
    divergences: list[dict],
    coverage: Coverage,
    query: str,
    expected,
    actual,
    context: str,
) -> None:
    """Compare the evidence lists; content means the hop-2 attach was seen.

    A non-empty evidence list with every `previous_jev_score` null is hop-1
    evidence, so it is not evidence of *this* item's payload; only a non-null
    previous score (on either side) makes the comparison content-bearing.
    """
    coverage.record(
        EVIDENCE_RECORDS,
        _evidence_has_previous(expected) or _evidence_has_previous(actual),
    )
    difference = _first_difference(expected, actual)
    if difference is None:
        return
    path, left, right, ulp = difference
    _add(divergences, EVIDENCE_RECORDS, query, left, right, context=f"{context}{path}", ulp=ulp)


def _numbers_equal(left, right) -> bool:
    if not (_is_number(left) and _is_number(right)):
        return False
    return float_bits(float(left)) == float_bits(float(right))


def _collation(left, right):
    """The reference-side code-point substitution between two term lists.

    Returns the recorded evidence, or `None` when the difference is a value
    difference the port owns.  The reference sorted with the code-point stub, so
    what it may legitimately produce is:

    * equal length and the same score at every position by `f64` bits;
    * every term present in both lists with identical exact fields and float
      bits;
    * inside every contiguous run of one tied score, the reference's terms are
      exactly the code-point-sorted prefix of that run's union of both sides'
      terms.  That is what the stub does to a tie: it keeps the code-point
      smallest `len(run)` terms, and the union holds every term either side
      selected.  A pure permutation is the same rule with a one-element union.

    A run whose union prefix is not the reference's list is the port's.  This
    rejects a substitution the stub could not have made — a replacement term
    that sorts inside the prefix, such as qc2's `QC-GARBAGE` — while still
    recording the `expansion_term_limit` cutoff tie of seed 4's `q6`, where the
    stub's four code-point-smallest terms are the reference list.  A term that
    sorts after the reference's cutoff is indistinguishable from a legitimate
    DUCET pick without the `pyuca` table; the run's `judge.reference_collation`
    row is where that residual is disclosed.
    """
    if not isinstance(left, list) or not isinstance(right, list):
        return None
    size = len(left)
    if size != len(right) or size < 2:
        return None
    if any(
        not isinstance(term, dict) or not isinstance(term.get("term"), str)
        for term in left + right
    ):
        return None
    left_terms = [term["term"] for term in left]
    right_terms = [term["term"] for term in right]
    if left_terms == right_terms:
        return None
    if len(set(left_terms)) != size or len(set(right_terms)) != size:
        return None
    if any(
        not _numbers_equal(expected["score"], actual["score"])
        for expected, actual in zip(left, right)
    ):
        return None
    runs = []
    position = 0
    while position < size:
        end = position + 1
        while end < size and _numbers_equal(
            left[end]["score"], left[position]["score"]
        ):
            end += 1
        run_left = left_terms[position:end]
        run_right = right_terms[position:end]
        if run_left != run_right:
            # A differing position outside a tie is the port's; inside a tie the
            # reference must be the stub's code-point prefix of the union.
            if len(run_left) < 2:
                return None
            union = sorted(set(run_left) | set(run_right))
            if run_left != union[: len(run_left)]:
                return None
            runs.append(
                {
                    "positions": [position, end],
                    "reference_only": sorted(set(run_left) - set(run_right)),
                    "port_only": sorted(set(run_right) - set(run_left)),
                }
            )
        position = end
    if not runs:
        return None
    left_by_term = {term["term"]: term for term in left}
    right_by_term = {term["term"]: term for term in right}
    shared = set(left_by_term) & set(right_by_term)
    if not shared:
        return None
    for name in shared:
        expected = left_by_term[name]
        actual = right_by_term[name]
        if any(expected.get(field) != actual.get(field) for field in TERM_EXACT):
            return None
        if any(
            not _numbers_equal(expected[field], actual[field])
            for field in TERM_FLOATS
        ):
            return None
    counts: dict[float, int] = {}
    for term in left:
        score = float(term["score"])
        counts[score] = counts.get(score, 0) + 1
    return {
        "reference": left_terms,
        "port": right_terms,
        "shared": sorted(shared),
        "reference_only": sorted(set(left_by_term) - set(right_by_term)),
        "port_only": sorted(set(right_by_term) - set(left_by_term)),
        "tie_scores": [
            repr(score) for score, count in sorted(counts.items()) if count > 1
        ],
        "runs": runs,
    }


def _compare_queries_by_term(
    divergences: list[dict],
    coverage: Coverage,
    query: str,
    expected,
    actual,
    context: str,
    terms: list[str],
) -> None:
    """Compare expansion queries for `terms` when the term order is a tie.

    `term_rank` and `ranking_expression` are derived from the term order, which
    the `judge.reference_collation` row already reports; every record is
    per-term, so what is compared here is independent of the tied-run order and
    of a cutoff tie's membership change.
    """
    item = retrieval_item("expansion_queries")
    coverage.record(item, bool(expected) or bool(actual))
    if not isinstance(expected, list) or not isinstance(actual, list):
        _add(
            divergences,
            item,
            query,
            expected,
            actual,
            context=f"{context}.expansion_queries",
        )
        return
    left_by_term = {entry.get("term"): entry for entry in expected}
    right_by_term = {entry.get("term"): entry for entry in actual}
    for term in terms:
        if term not in left_by_term or term not in right_by_term:
            _add(
                divergences,
                item,
                query,
                term in left_by_term,
                term in right_by_term,
                context=f"{context}.expansion_queries[{term!r}]",
            )
            continue
        for field in ("kind", "match_expression", "retrieved_count", "selected"):
            difference = _first_difference(
                left_by_term[term].get(field, MISSING_VALUE),
                right_by_term[term].get(field, MISSING_VALUE),
            )
            if difference is None:
                continue
            path, left, right, ulp = difference
            _add(
                divergences,
                item,
                query,
                left,
                right,
                context=f"{context}.expansion_queries[{term!r}].{field}{path}",
                ulp=ulp,
            )


def _compare_trace(
    divergences: list[dict],
    coverage: Coverage,
    query: str,
    expected: list[dict],
    actual: list[dict],
    qid: str,
    reference_collator: str | None,
) -> None:
    _compare(
        divergences,
        coverage,
        TRACE_COUNT,
        query,
        len(expected),
        len(actual),
        qid,
    )
    _compare(
        divergences,
        coverage,
        TRACE_ORDER,
        query,
        [entry["kind"] for entry in expected],
        [entry["kind"] for entry in actual],
        qid,
    )
    for position in range(min(len(expected), len(actual))):
        left, right = expected[position], actual[position]
        context = f"{qid} trace[{position}]"
        if left["kind"] != right["kind"]:
            # `TRACE_ORDER` already named the position; scoring fields against
            # the other record kind would only repeat it.
            continue
        collation = (
            _collation(
                left["record"].get("term_scores"),
                right["record"].get("term_scores"),
            )
            if left["kind"] == "retrieval" and reference_collator == COLLATOR_STUB
            else None
        )
        if collation is not None:
            coverage.record(retrieval_item("terms"), True)
            coverage.record(retrieval_item("term_scores"), True)
            _add(
                divergences,
                REFERENCE_COLLATION,
                query,
                collation["reference"],
                collation["port"],
                context=f"{context}.term_scores",
                reference_side=True,
                mechanism=REFERENCE_COLLATION_MECHANISM,
                tie_scores=collation["tie_scores"],
                shared_terms=collation["shared"],
                reference_only_terms=collation["reference_only"],
                port_only_terms=collation["port_only"],
                tie_runs=collation["runs"],
                anchor="golden/manifest.json pyuca 9.0.0; Gate B sortkeys",
            )
        # The keys the records actually carry, not a hand-maintained list: a
        # field a driver starts emitting is compared (against `MISSING_VALUE`
        # when only one side has it) even before it is named in the table.
        fields = list(left["record"])
        fields.extend(key for key in right["record"] if key not in left["record"])
        for field in fields:
            if collation is not None and field in ("terms", "term_scores"):
                # The tied-run difference is the recorded reference-side
                # substitution; `_collation` proved the reference's terms are
                # the code-point prefix and every shared term's values agree.
                continue
            if collation is not None and field == "expansion_queries":
                _compare_queries_by_term(
                    divergences,
                    coverage,
                    query,
                    left["record"].get(field),
                    right["record"].get(field),
                    context,
                    collation["shared"],
                )
                continue
            _compare(
                divergences,
                coverage,
                (
                    retrieval_item(field)
                    if left["kind"] == "retrieval"
                    else judge_item(field)
                ),
                query,
                left["record"].get(field, MISSING_VALUE),
                right["record"].get(field, MISSING_VALUE),
                f"{context}.{field}",
            )


def counts_by_item(divergences: list[dict]) -> dict[str, int]:
    """Divergences per item name, for the summary tables."""
    counts: dict[str, int] = {}
    for divergence in divergences:
        item = divergence["item"]
        counts[item] = counts.get(item, 0) + 1
    return counts
