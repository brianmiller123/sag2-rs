#!/usr/bin/env python3
"""Regressions for the judge-loop comparator's own trustworthiness.

Run with `python3 tools/differential/test_judge_comparator.py`.

These drive the shipped comparator with crafted surfaces, so they need no build
and no reference checkout.  Each mutation of the port side must produce a named
item and a non-zero process status, which is the acceptance evidence that the
comparator is not vacuous:

* one ULP on a candidate's `jev_score`;
* two candidates reordered;
* one candidate dropped;
* a tampered trace field (a judge counter, a trace score, a retrieval id);
* a corpus-fingerprint mismatch, which must be reported *before* the reference
  run instead of comparing two different corpora;
* a dump-header parameter mismatch.

The single non-divergence is also pinned: the reference's zero
`query_context_score` is the Python `int` `0` while the port's is `f64`, and
numbers are compared by the bits of their value.
"""

from __future__ import annotations

import copy
import hashlib
import json
import math
import os
import sqlite3
import sys
import unittest
from pathlib import Path
from unittest import mock

# `run` re-execs itself unless the hash seed is pinned; pin it before import.
os.environ["PYTHONHASHSEED"] = "0"
sys.path.insert(0, str(Path(__file__).resolve().parent))

import compare_judge  # noqa: E402  - local module after the path insert
import compare_query  # noqa: E402
import judge_port  # noqa: E402
import judge_reference  # noqa: E402
import run  # noqa: E402


def retrieval_record() -> dict:
    return {
        "stage": "expansion",
        "hop": 1,
        "count": 1,
        "candidate_document_ids": [2],
        "candidate_ids": [2],
        "terms": ["term"],
        "term_scores": [
            {
                "term": "term",
                "score": 1.5,
                "unweighted_score": 1.5,
                "seed_weight": 1.0,
                "seed_jev_score": 0.5,
                "term_frequency": 1,
                "document_frequency": 1,
                # The reference's `max(0, 0.0)` keeps the int literal
                # (`sag2.py:641`); the port's field is `f64`.
                "query_context_score": 0,
                "seed_document_id": 2,
                "kind": "word",
            }
        ],
        "expansion_queries": [
            {
                "term": "term",
                "term_rank": 1,
                "kind": "word",
                "match_expression": '"term"',
                "ranking_expression": '"term"',
                "retrieved_count": 1,
                "selected": [
                    {"document_id": 2, "bm25_rank": 1, "bm25_score": 1.5}
                ],
            }
        ],
    }


def judge_record() -> dict:
    return {
        "stage": "jev",
        "hop": 1,
        "count": 2,
        "carried_seed_count": 1,
        "protected_bm25_count": 2,
        "evidence_ids": [2],
        "scores": [{"id": 2, "score": 0.5}, {"id": 1, "score": 0.25}],
        "batches": [],
    }


#: One `--context` payload: a compact state and one question, as both drivers
#: record them (`plans/context-parity.md` §2).
PAYLOAD_STATE = (
    '{"original_question":"query","previously_retrieved_evidence":[],'
    '"current_search_query": "query"}'
)
PAYLOAD_QUESTIONS = (
    '{"candidate_2":{"type":"noul","instructions":{"question":"criterion",'
    '"candidate_title":"two","candidate_passage":"two\\nbody"}}}'
)


def payload_record(state: str = PAYLOAD_STATE, questions: str = PAYLOAD_QUESTIONS) -> dict:
    return {
        "state": state,
        "state_sha256": hashlib.sha256(state.encode("utf-8")).hexdigest(),
        "questions": questions,
        "heading": [False],
        "batches": [1],
    }


def reference_record() -> dict:
    return {
        "qid": "q0",
        "query": "query",
        "error": None,
        "baseline": [
            {"rank": 0, "id": 1, "document_id": 1},
            {"rank": 1, "id": 2, "document_id": 2},
        ],
        "candidates": [
            {
                "rank": 0,
                "id": 2,
                "document_id": 2,
                "hop": 0,
                "jev_score": 0.5,
                "fusion_score": 1 / 61,
                "previous_jev_score": None,
            },
            {
                "rank": 1,
                "id": 1,
                "document_id": 1,
                "hop": 0,
                "jev_score": 0.25,
                "fusion_score": 1 / 62,
                "previous_jev_score": None,
            },
        ],
        "trace": [
            {"kind": "retrieval", "record": retrieval_record()},
            {"kind": "judge", "record": judge_record()},
        ],
        "pool_ids": [[2, 1]],
        "pool_values": [[0.5, None]],
        "evidence": [
            [
                {
                    "id": 2,
                    "title": "two",
                    "jev_score": 0.5,
                    "previous_jev_score": None,
                }
            ]
        ],
        "payloads": [],
        "usage": {
            "requests": 2,
            "judgments": 4,
            "input_tokens": 0,
            "output_tokens": 0,
            "batches": 0,
        },
        "algorithm": "SAG2",
    }


def surfaces() -> tuple[dict, dict]:
    """A reference surface and a port surface that agree on every item."""
    reference = {"q0": reference_record()}
    port = copy.deepcopy(reference)
    return reference, port


def payload_surfaces() -> tuple[dict, dict]:
    """Two surfaces that agree, with one recorded `--context` payload."""
    reference, port = surfaces()
    reference["q0"]["payloads"] = [payload_record()]
    port["q0"]["payloads"] = [payload_record()]
    return reference, port


def divergences(reference: dict, port: dict) -> list[dict]:
    compared, _ = compare_judge.compare(reference, port)
    return compared


def dump_escape(value: str) -> str:
    """`crates/sag2-bench/src/dump.rs::escape`, the dump's field encoding."""
    return (
        value.replace("\\", "\\\\")
        .replace("\t", "\\t")
        .replace("\n", "\\n")
        .replace("\r", "\\r")
    )


def dump_rows(record: dict) -> list[str]:
    """One record as the `search-dump` TSV rows `judge_port.parse` reads back.

    Every field goes through the port's `dump::escape`; records are the
    `compact_json`/`json.dumps` text the drivers emit.  Payload rows are
    emitted only when the record has `payloads` (a `--context` run).
    """
    rows = [
        "# judge parity",
        "# context none",
        "# corpus_fingerprint " + "0" * 64,
        "# max_hops 1",
        "# candidate_k 100",
        "# seed_k 10",
        "# expansion_term_limit 20",
    ]

    def row(*fields: str) -> None:
        rows.append("\t".join(dump_escape(field) for field in fields))

    def compact(value) -> str:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))

    for entry in record["baseline"]:
        row(
            "q0",
            "baseline",
            str(entry["rank"]),
            str(entry["id"]),
            str(entry["document_id"]),
        )
    for entry in record["candidates"]:
        row(
            "q0",
            "candidate",
            str(entry["rank"]),
            str(entry["id"]),
            str(entry["document_id"]),
            str(entry["hop"]),
            repr(entry["jev_score"]),
            repr(entry["fusion_score"]),
            "null",
        )
    for position, entry in enumerate(record["trace"]):
        row("q0", "trace." + entry["kind"], str(position), compact(entry["record"]))
    for hop, (ids, values, evidence) in enumerate(
        zip(record["pool_ids"], record["pool_values"], record["evidence"])
    ):
        for item, payload in (
            ("judge.pool.ids", ids),
            ("judge.pool.values", values),
            ("judge.evidence.records", evidence),
        ):
            row("q0", item, str(hop), compact(payload))
    for hop, payload in enumerate(record.get("payloads") or []):
        row("q0", "judge.payload.state", str(hop), payload["state"])
        row("q0", "judge.payload.state_sha256", str(hop), payload["state_sha256"])
        for index in range(len(payload["batches"])):
            row(
                "q0",
                "judge.payload.questions",
                str(hop),
                str(index),
                payload["questions"],
            )
            row(
                "q0",
                "judge.payload.heading",
                str(hop),
                str(index),
                compact(payload["heading"]),
            )
            row(
                "q0",
                "judge.payload.batch",
                str(hop),
                str(index),
                str(payload["batches"][index]),
            )
    usage = record["usage"]
    row(
        "q0",
        "usage",
        str(usage["requests"]),
        str(usage["judgments"]),
        str(usage["input_tokens"]),
        str(usage["output_tokens"]),
        str(usage["batches"]),
    )
    row("q0", "algorithm", record["algorithm"])
    return rows


class MutationTest(unittest.TestCase):
    def test_identical_surfaces_agree(self):
        reference, port = surfaces()
        self.assertEqual([], divergences(reference, port))

    def test_one_ulp_jev_score_is_named(self):
        reference, port = surfaces()
        candidate = port["q0"]["candidates"][0]
        candidate["jev_score"] = math.nextafter(candidate["jev_score"], math.inf)

        compared = divergences(reference, port)

        items = [divergence["item"] for divergence in compared]
        self.assertEqual([compare_judge.CANDIDATE_JEV], items)
        self.assertEqual(1, compared[0]["ulp"])
        self.assertIn("q0 candidates.jev_score[0]", compared[0]["context"])

    def test_one_ulp_trace_score_is_named(self):
        reference, port = surfaces()
        score = port["q0"]["trace"][1]["record"]["scores"][0]
        score["score"] = math.nextafter(score["score"], math.inf)

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.judge_item("scores")],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual(1, compared[0]["ulp"])

    def test_reordered_candidates_are_named(self):
        reference, port = surfaces()
        port["q0"]["candidates"].reverse()
        for rank, candidate in enumerate(port["q0"]["candidates"]):
            candidate["rank"] = rank

        compared = divergences(reference, port)

        self.assertIn(
            compare_judge.CANDIDATE_IDS,
            [divergence["item"] for divergence in compared],
        )
        self.assertNotIn(
            compare_judge.CANDIDATE_COUNT,
            [divergence["item"] for divergence in compared],
        )

    def test_dropped_candidate_is_named(self):
        reference, port = surfaces()
        port["q0"]["candidates"].pop()

        compared = divergences(reference, port)
        items = [divergence["item"] for divergence in compared]

        self.assertIn(compare_judge.CANDIDATE_COUNT, items)
        self.assertIn(compare_judge.CANDIDATE_IDS, items)

    def test_tampered_judge_counter_is_named(self):
        reference, port = surfaces()
        port["q0"]["trace"][1]["record"]["carried_seed_count"] = 7

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.judge_item("carried_seed_count")],
            [divergence["item"] for divergence in compared],
        )

    def test_tampered_retrieval_id_is_named(self):
        reference, port = surfaces()
        port["q0"]["trace"][0]["record"]["candidate_ids"] = [9]

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.retrieval_item("candidate_ids")],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual("q0 trace[0].candidate_ids[0]", compared[0]["context"])

    def test_pool_order_is_named(self):
        # `JudgeTrace.scores` is `ranked(retained)`, so a reordered pool only
        # shows up in the judge's own recorded input.
        reference, port = surfaces()
        port["q0"]["pool_ids"] = [[1, 2]]

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.POOL_IDS],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual("q0 pool.ids[0][0]", compared[0]["context"])

    def test_a_replaced_duplicate_value_is_named(self):
        # The pool's ids are unchanged; only the value the duplicate carried
        # differs (a raw `protected` object replaced by the carried one, or the
        # reverse).  Without `judge.pool.values` this would pass.  Round 1 is
        # the carried round; round 0 is the pre-judge pool.
        reference, port = surfaces()
        reference["q0"]["pool_values"] = [[None, None], [0.5, None]]
        port["q0"]["pool_values"] = [[None, None], [None, None]]

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.POOL_VALUES],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual("q0 pool.values[1][0]", compared[0]["context"])

    def test_a_changed_carried_value_is_named_and_content_bearing(self):
        # A hop>=1 pool hands an already-scored seed over again; changing that
        # carried value is the regression the item exists to catch, and it must
        # still count as content (the null-only case is what was hollow).
        reference, port = surfaces()
        reference["q0"]["pool_values"] = [[None, None], [0.5, None]]
        port["q0"]["pool_values"] = [[None, None], [0.25, None]]

        compared, coverage = compare_judge.compare(reference, port)

        self.assertEqual(
            [compare_judge.POOL_VALUES],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual("q0 pool.values[1][0]", compared[0]["context"])
        self.assertEqual(1, coverage.content.get(compare_judge.POOL_VALUES))

    def test_the_hop_two_evidence_attach_is_named(self):
        reference, port = surfaces()
        port["q0"]["evidence"][0][0]["previous_jev_score"] = 0.25

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.EVIDENCE_RECORDS],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual(
            "q0 evidence[0][0].previous_jev_score", compared[0]["context"]
        )

    def test_an_unlisted_trace_field_is_compared(self):
        # The field list is derived from the records, not from a table tuple: a
        # dump that starts emitting a new `JudgeTrace` field cannot be dropped
        # by forgetting to list it.
        reference, port = surfaces()
        reference["q0"]["trace"][1]["record"]["new_field"] = 1
        port["q0"]["trace"][1]["record"]["new_field"] = 2

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.judge_item("new_field")],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual("q0 trace[1].new_field", compared[0]["context"])

        port["q0"]["trace"][1]["record"].pop("new_field")
        compared = divergences(reference, port)
        self.assertEqual(
            [compare_judge.judge_item("new_field")],
            [divergence["item"] for divergence in compared],
        )


    # -- the `--context` payload rows --------------------------------------

    def test_a_state_byte_change_names_the_row_and_the_offset(self):
        reference, port = payload_surfaces()
        port["q0"]["payloads"][0]["state"] = port["q0"]["payloads"][0]["state"][:-1]

        compared = divergences(reference, port)

        items = [divergence["item"] for divergence in compared]
        self.assertEqual([compare_judge.PAYLOAD_STATE], items)
        state = next(
            divergence
            for divergence in compared
            if divergence["item"] == compare_judge.PAYLOAD_STATE
        )
        self.assertIn("payload[0].state offset", state["context"])
        self.assertIn("\"query\"}".strip("\\"), state["expected"])

    def test_the_offset_is_a_utf8_byte_offset(self):
        reference, port = payload_surfaces()
        # Two CJK characters (3 bytes each) before the first difference.
        prefix = '{"original_question":"内存",'
        reference["q0"]["payloads"][0]["state"] = prefix + "A}"
        port["q0"]["payloads"][0]["state"] = prefix + "B}"

        compared = divergences(reference, port)

        state = next(
            divergence
            for divergence in compared
            if divergence["item"] == compare_judge.PAYLOAD_STATE
        )
        self.assertEqual(len(prefix.encode("utf-8")), state["offset"])
        self.assertGreater(state["offset"], len(prefix))

    def test_a_state_hash_change_is_named_on_its_own_row(self):
        reference, port = payload_surfaces()
        port["q0"]["payloads"][0]["state_sha256"] = "0" * 64

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.PAYLOAD_STATE_SHA256],
            [divergence["item"] for divergence in compared],
        )

    def test_a_question_key_reorder_names_the_row(self):
        reference, port = payload_surfaces()
        reordered = (
            '{"candidate_2":{"instructions":{"question":"criterion",'
            '"candidate_title":"two","candidate_passage":"two\\nbody"},"type":"noul"}}'
        )
        port["q0"]["payloads"][0]["questions"] = reordered

        compared = divergences(reference, port)

        items = [divergence["item"] for divergence in compared]
        self.assertEqual([compare_judge.PAYLOAD_QUESTIONS], items)
        self.assertIn("payload[0].questions offset", compared[0]["context"])

    def test_a_heading_flag_change_names_the_row(self):
        reference, port = payload_surfaces()
        port["q0"]["payloads"][0]["heading"] = [True]

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.PAYLOAD_HEADING],
            [divergence["item"] for divergence in compared],
        )
        self.assertIn("payload[0].heading", compared[0]["context"])

    def test_a_batch_boundary_change_is_not_compared(self):
        reference, port = payload_surfaces()
        port["q0"]["payloads"][0]["batches"] = [2]

        self.assertEqual([], divergences(reference, port))

    def test_a_dropped_payload_is_named(self):
        reference, port = payload_surfaces()
        port["q0"]["payloads"].append(copy.deepcopy(port["q0"]["payloads"][0]))

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.PAYLOAD_COUNT],
            [divergence["item"] for divergence in compared],
        )

    def test_payload_rows_are_in_the_table(self):
        for item in (
            compare_judge.PAYLOAD_COUNT,
            compare_judge.PAYLOAD_STATE,
            compare_judge.PAYLOAD_STATE_SHA256,
            compare_judge.PAYLOAD_QUESTIONS,
            compare_judge.PAYLOAD_HEADING,
        ):
            self.assertIn(item, compare_judge.TABLE_ITEMS)

    def test_each_mutation_exits_one(self):
        mutations = (
            lambda surface: surface["q0"]["candidates"][0].update(
                jev_score=math.nextafter(
                    surface["q0"]["candidates"][0]["jev_score"], math.inf
                )
            ),
            lambda surface: surface["q0"]["candidates"].reverse(),
            lambda surface: surface["q0"]["candidates"].pop(),
            lambda surface: surface["q0"]["trace"][1]["record"].update(
                count=99
            ),
        )
        reference, _ = surfaces()
        for position, mutate in enumerate(mutations, start=1):
            with self.subTest(mutation=position):
                port = copy.deepcopy(reference)
                mutate(port)
                total = len(divergences(reference, port))
                self.assertGreater(total, 0)
                self.assertEqual(1, run.exit_status(total))
        self.assertEqual(0, run.exit_status(0))

    def test_reference_int_zero_matches_port_float_zero(self):
        reference, port = surfaces()
        port["q0"]["trace"][0]["record"]["term_scores"][0][
            "query_context_score"
        ] = 0.0
        self.assertEqual([], divergences(reference, port))

    def test_large_integer_ids_compare_exactly(self):
        # Above 2^53, two distinct integers are one double; the comparison must
        # stay exact and must not attach a meaningless ULP distance.
        reference, port = surfaces()
        big = 2**53
        reference["q0"]["candidates"][0]["id"] = big
        port["q0"]["candidates"][0]["id"] = big + 1

        compared = divergences(reference, port)

        self.assertEqual(
            [compare_judge.CANDIDATE_IDS],
            [divergence["item"] for divergence in compared],
        )
        self.assertNotIn("ulp", compared[0])
        self.assertEqual("q0 candidates.id[0]", compared[0]["context"])


class PremiseTest(unittest.TestCase):
    def test_fingerprint_mismatch_is_named_and_skips_the_reference_run(self):
        port_surface = {
            "meta": {
                "judge": "parity",
                "corpus_fingerprint": "0" * 64,
                "max_hops": "0",
                "candidate_k": "100",
                "seed_k": "10",
                "expansion_term_limit": "20",
            },
            "queries": {},
        }
        sag2 = mock.Mock()
        sag2.CorpusIndex.return_value = mock.Mock()
        with mock.patch.object(
            run.judge_port, "dump", return_value=port_surface
        ), mock.patch.object(run.judge_reference, "dump") as reference_dump:
            entries = run.evaluate_judge(
                sag2,
                Path("sag2-bench"),
                [],
                b"corpus",
                Path("reference.sqlite"),
                Path("port.sqlite"),
                Path("/tmp"),
                ["query"],
                0,
                [("default", {"candidate_k": 100, "seed_k": 10, "expansion_term_limit": 20})],
            )

        reference_dump.assert_not_called()
        self.assertEqual(1, len(entries))
        self.assertEqual(
            [compare_judge.FINGERPRINT],
            [divergence["item"] for divergence in entries[0]["divergences"]],
        )
        self.assertEqual(1, run.exit_status(len(entries[0]["divergences"])))

    def test_parameter_mismatch_is_named(self):
        compared = compare_judge.compare_parameters(
            {"max_hops": "2", "candidate_k": "7", "seed_k": "3", "expansion_term_limit": "5"},
            {"max_hops": 2, "candidate_k": 7, "seed_k": 3, "expansion_term_limit": 20},
        )
        self.assertEqual(
            [compare_judge.PARAMETERS],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual("expansion_term_limit", compared[0]["context"])


def expansion_surface(order: list[str], scores: dict[str, float]) -> dict:
    """One hop's retrieval record with `order`'s terms and their scores."""
    return {
        "stage": "expansion",
        "hop": 1,
        "count": 1,
        "candidate_document_ids": [1],
        "candidate_ids": [1],
        "terms": list(order),
        "term_scores": [
            {
                "term": name,
                "score": scores[name],
                "unweighted_score": scores[name],
                "seed_weight": 1.0,
                "seed_jev_score": 0.5,
                "term_frequency": 1,
                "document_frequency": 1,
                "query_context_score": 0,
                "seed_document_id": 1,
                "kind": "word",
            }
            for name in order
        ],
        "expansion_queries": [
            {
                "term": name,
                "term_rank": rank + 1,
                "kind": "word",
                "match_expression": f'"{name}"',
                "ranking_expression": " OR ".join(f'"{other}"' for other in order),
                "retrieved_count": 1,
                "selected": [
                    {"document_id": 1, "bm25_rank": 1, "bm25_score": scores[name]}
                ],
            }
            for rank, name in enumerate(order)
        ],
    }


def record_pair(left: dict, right: dict) -> tuple[dict, dict]:
    """A reference and port surface whose hop-1 retrieval record differs."""
    reference = {"q0": reference_record()}
    reference["q0"]["trace"][0] = {"kind": "retrieval", "record": left}
    port = copy.deepcopy(reference)
    port["q0"]["trace"][0]["record"] = right
    return reference, port


class CollationTest(unittest.TestCase):
    """The reference's absent `pyuca` orders exact-score ties by code point."""

    def test_a_tie_permutation_is_a_reference_side_substitution(self):
        left = expansion_surface(["a", "b", "c"], {"a": 1.5, "b": 1.5, "c": 1.0})
        right = expansion_surface(["b", "a", "c"], {"a": 1.5, "b": 1.5, "c": 1.0})
        reference, port = record_pair(left, right)

        compared, _ = compare_judge.compare(
            reference, port, compare_query.COLLATOR_STUB
        )

        self.assertEqual(
            [compare_judge.REFERENCE_COLLATION],
            [divergence["item"] for divergence in compared],
        )
        self.assertTrue(compared[0]["reference_side"])
        self.assertEqual(0, run.exit_status(0))

    def test_a_real_collator_keeps_the_order_a_port_divergence(self):
        left = expansion_surface(["a", "b", "c"], {"a": 1.5, "b": 1.5, "c": 1.0})
        right = expansion_surface(["b", "a", "c"], {"a": 1.5, "b": 1.5, "c": 1.0})
        reference, port = record_pair(left, right)

        compared, _ = compare_judge.compare(reference, port, "9.0.0")

        items = [divergence["item"] for divergence in compared]
        self.assertIn(compare_judge.retrieval_item("terms"), items)
        self.assertNotIn(compare_judge.REFERENCE_COLLATION, items)

    def test_a_permutation_across_different_scores_is_a_port_divergence(self):
        left = expansion_surface(["a", "b", "c"], {"a": 1.5, "b": 1.0, "c": 0.5})
        right = expansion_surface(["b", "a", "c"], {"a": 1.5, "b": 1.0, "c": 0.5})
        reference, port = record_pair(left, right)

        compared, _ = compare_judge.compare(
            reference, port, compare_query.COLLATOR_STUB
        )

        items = [divergence["item"] for divergence in compared]
        self.assertIn(compare_judge.retrieval_item("terms"), items)
        self.assertNotIn(compare_judge.REFERENCE_COLLATION, items)

    def test_a_boundary_tie_change_is_a_reference_side_substitution(self):
        left = expansion_surface(["a", "b", "c"], {"a": 1.5, "b": 1.5, "c": 1.5})
        right = expansion_surface(["a", "d", "c"], {"a": 1.5, "d": 1.5, "c": 1.5})
        reference, port = record_pair(left, right)

        compared, _ = compare_judge.compare(
            reference, port, compare_query.COLLATOR_STUB
        )

        self.assertEqual(
            [compare_judge.REFERENCE_COLLATION],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual(["b"], compared[0]["reference_only_terms"])
        self.assertEqual(["d"], compared[0]["port_only_terms"])

    def test_an_untied_substitution_is_a_port_divergence(self):
        left = expansion_surface(["a", "b", "c"], {"a": 3.0, "b": 2.0, "c": 1.0})
        right = expansion_surface(["a", "d", "c"], {"a": 3.0, "d": 2.0, "c": 1.0})
        reference, port = record_pair(left, right)

        compared, _ = compare_judge.compare(
            reference, port, compare_query.COLLATOR_STUB
        )

        items = [divergence["item"] for divergence in compared]
        self.assertIn(compare_judge.retrieval_item("terms"), items)
        self.assertIn(compare_judge.retrieval_item("term_scores"), items)
        self.assertNotIn(compare_judge.REFERENCE_COLLATION, items)

    def test_a_shared_term_value_change_is_a_port_divergence(self):
        left = expansion_surface(["a", "b", "c"], {"a": 1.5, "b": 1.5, "c": 1.0})
        right = expansion_surface(["b", "a", "c"], {"a": 1.5, "b": 1.5, "c": 1.0})
        right["term_scores"][2]["query_context_score"] = 0.5
        reference, port = record_pair(left, right)

        compared, _ = compare_judge.compare(
            reference, port, compare_query.COLLATOR_STUB
        )

        items = [divergence["item"] for divergence in compared]
        self.assertIn(compare_judge.retrieval_item("term_scores"), items)
        self.assertNotIn(compare_judge.REFERENCE_COLLATION, items)

    def test_a_cutoff_membership_tie_is_a_reference_side_substitution(self):
        # The seed-4 q6 shape: one unique-score term, then four tied slots.  The
        # reference's stub keeps the four code-point-smallest of the union, so
        # the membership difference at the `expansion_term_limit` cutoff is the
        # reference's, not the port's.
        scores = {
            "각": 21.0,
            "hangul": 12.0,
            "jamo": 12.0,
            "precomposed": 12.0,
            "standalone": 12.0,
            "ä": 12.0,
            "ñ": 12.0,
        }
        left = expansion_surface(
            ["각", "hangul", "jamo", "precomposed", "standalone"], scores
        )
        right = expansion_surface(["각", "ä", "hangul", "jamo", "ñ"], scores)
        reference, port = record_pair(left, right)

        compared, _ = compare_judge.compare(
            reference, port, compare_query.COLLATOR_STUB
        )

        self.assertEqual(
            [compare_judge.REFERENCE_COLLATION],
            [divergence["item"] for divergence in compared],
        )
        self.assertEqual(
            ["precomposed", "standalone"], compared[0]["reference_only_terms"]
        )
        self.assertEqual(["ä", "ñ"], compared[0]["port_only_terms"])

    def test_a_replacement_the_stub_could_not_select_is_a_port_divergence(self):
        # qc2's reproduction: replacing a port-only tied term with `QC-GARBAGE`
        # keeps the scores and shared fields, but the stub would have selected
        # `QC-GARBAGE` before `hangul` (code point 0x51 < 0x68), so the
        # reference list is not the code-point prefix of the union.
        scores = {
            "각": 21.0,
            "hangul": 12.0,
            "jamo": 12.0,
            "precomposed": 12.0,
            "standalone": 12.0,
            "QC-GARBAGE": 12.0,
            "ñ": 12.0,
        }
        left = expansion_surface(
            ["각", "hangul", "jamo", "precomposed", "standalone"], scores
        )
        right = expansion_surface(["각", "QC-GARBAGE", "hangul", "jamo", "ñ"], scores)
        reference, port = record_pair(left, right)

        compared, _ = compare_judge.compare(
            reference, port, compare_query.COLLATOR_STUB
        )

        items = [divergence["item"] for divergence in compared]
        self.assertIn(compare_judge.retrieval_item("terms"), items)
        self.assertIn(compare_judge.retrieval_item("term_scores"), items)
        self.assertNotIn(compare_judge.REFERENCE_COLLATION, items)
        self.assertEqual(1, run.exit_status(len(compared)))


class CoverageTest(unittest.TestCase):
    def test_an_always_empty_item_is_reported_missing(self):
        reference, port = surfaces()
        port["q0"]["trace"] = []
        reference["q0"]["trace"] = []

        _, coverage = compare_judge.compare(reference, port)

        missing = coverage.missing()
        self.assertIn(compare_judge.retrieval_item("terms"), missing)
        self.assertNotIn(compare_judge.BASELINE_IDS, missing)

    def test_the_host_op_exemption_clears_the_expansion_items(self):
        reference, port = surfaces()
        port["q0"]["trace"] = []
        reference["q0"]["trace"] = []

        _, coverage = compare_judge.compare(reference, port)

        missing = coverage.missing(
            {
                compare_judge.retrieval_item("terms"),
                compare_judge.retrieval_item("expansion_queries"),
            }
        )
        self.assertNotIn(compare_judge.retrieval_item("terms"), missing)

    def test_evidence_counts_content_only_with_a_previous_score(self):
        reference, port = surfaces()
        _, coverage = compare_judge.compare(reference, port)
        self.assertNotIn(compare_judge.EVIDENCE_RECORDS, coverage.content)

        reference["q0"]["evidence"][0][0]["previous_jev_score"] = 0.25
        port["q0"]["evidence"][0][0]["previous_jev_score"] = 0.25
        _, coverage = compare_judge.compare(reference, port)
        self.assertIn(compare_judge.EVIDENCE_RECORDS, coverage.content)

    def test_pool_values_are_content_only_when_a_value_was_carried(self):
        # Round 0 is the pre-judge pool: `[None, None]` is a non-empty list but
        # not evidence of a carried value, so it must not claim content (the
        # item is not exempted; a hop-0-only run is refused rather than
        # credited).
        reference, port = surfaces()
        reference["q0"]["pool_values"] = [[None, None]]
        port["q0"]["pool_values"] = [[None, None]]

        compared, coverage = compare_judge.compare(reference, port)

        self.assertEqual([], compared)
        self.assertNotIn(compare_judge.POOL_VALUES, coverage.content)
        self.assertEqual(1, coverage.empty.get(compare_judge.POOL_VALUES))
        self.assertIn(compare_judge.POOL_VALUES, coverage.missing())

        # A non-null round-0 element is not a carried value either: hop 0 is
        # never scored, so a shared change that starts stamping it must not
        # turn this item into content.
        reference["q0"]["pool_values"] = [[0.5, None]]
        port["q0"]["pool_values"] = [[0.5, None]]
        _, coverage = compare_judge.compare(reference, port)

        self.assertNotIn(compare_judge.POOL_VALUES, coverage.content)
        self.assertEqual(1, coverage.empty.get(compare_judge.POOL_VALUES))

        # Round >= 1 carries a previous round's score: that is the comparison.
        reference["q0"]["pool_values"] = [[None, None], [0.5, None]]
        port["q0"]["pool_values"] = [[None, None], [0.5, None]]
        _, coverage = compare_judge.compare(reference, port)

        self.assertEqual(1, coverage.content.get(compare_judge.POOL_VALUES))
        self.assertNotIn(compare_judge.POOL_VALUES, coverage.empty)
        self.assertNotIn(compare_judge.POOL_VALUES, coverage.missing())

    def test_a_hop_zero_value_can_never_satisfy_the_vacuity_guard(self):
        # Both sides spuriously stamp round 0 and agree on it: no divergence,
        # but nothing carried was compared, so the item stays empty and a
        # hop-0-only run is refused.
        reference, port = surfaces()
        reference["q0"]["pool_values"] = [[0.5, None]]
        port["q0"]["pool_values"] = [[0.5, None]]

        compared, coverage = compare_judge.compare(reference, port)

        self.assertEqual([], compared)
        self.assertNotIn(compare_judge.POOL_VALUES, coverage.content)
        with self.assertRaises(run.HarnessError):
            run.assert_judge_coverage(
                [{"judge": {"coverage": coverage.as_dict()}}], (0,)
            )

    def test_the_final_candidate_previous_score_is_not_coverage_tracked(self):
        # Every final candidate is a post-judge object, so the field is null on
        # both sides; the hop-2 attach is compared where it exists.
        self.assertNotIn(
            compare_judge.CANDIDATE_PREVIOUS, compare_judge.COVERAGE_ITEMS
        )


class VacuityGuardTest(unittest.TestCase):
    """A stage that ran and compared nothing is vacuous, not absent."""

    def error_surfaces(self) -> tuple[dict, dict]:
        reference, port = surfaces()
        error = {"class": "sqlite", "detail": "boom"}
        reference["q0"]["error"] = dict(error)
        port["q0"]["error"] = dict(error)
        return reference, port

    def test_an_all_error_judge_run_is_a_coverage_failure(self):
        compared, coverage = compare_judge.compare(*self.error_surfaces())
        self.assertEqual([], compared)
        self.assertEqual({}, coverage.content)
        self.assertEqual({}, coverage.empty)

        with self.assertRaises(run.HarnessError):
            run.assert_judge_coverage(
                [{"judge": {"coverage": coverage.as_dict()}}], (1,)
            )

    def test_an_all_error_query_stage_is_not_skipped_by_a_judge_stage(self):
        _, judge_coverage = compare_judge.compare(*self.error_surfaces())
        result = {
            "query": {"coverage": compare_query.Coverage().as_dict()},
            "judge": {"coverage": judge_coverage.as_dict()},
        }

        with self.assertRaises(run.HarnessError):
            run.assert_coverage([result])

    def test_a_judge_only_run_skips_the_query_guard(self):
        run.assert_coverage([{"judge": {"coverage": {}}}])

    def test_a_build_only_run_still_refuses(self):
        with self.assertRaises(run.HarnessError):
            run.assert_coverage([{}])

    def test_a_run_without_a_judge_stage_is_absent_not_vacuous(self):
        run.assert_judge_coverage([{"checks": {}}], (1,))


def fts5_expression_error() -> sqlite3.OperationalError:
    """A real FTS5 expression-parser refusal, as `search_sag2` would see it."""
    db = sqlite3.connect(":memory:")
    try:
        db.execute("CREATE VIRTUAL TABLE chunk_fts USING fts5(content)")
        try:
            db.execute(
                "SELECT rowid FROM chunk_fts WHERE chunk_fts MATCH ?", ("a:",)
            ).fetchone()
        except sqlite3.OperationalError as error:
            return error
    finally:
        db.close()
    raise AssertionError("the FTS5 parser accepted a bare column filter")


def identity(klass: str, detail: str, *frames: str) -> dict:
    """An error identity exactly as `query_reference.error_identity` records it.

    The class, the whitespace-collapsed detail, and the `sag2.py` frames that
    raised the exception.  `judge_reference.is_documented_failure` anchors on
    the innermost frame, so these are the real paths a driver bug and a
    documented refusal produce.
    """
    return {"class": klass, "detail": detail, "call_path": list(frames)}


REPAIR_REFUSAL = identity(
    "key_error", "'i̇stanbul'", "sag2.py:958:search_sag2", *compare_query.REFUSAL_FRAMES
)
MATCH_REFUSAL = identity(
    "key_error",
    "'i̇stanbul'",
    "sag2.py:954:search_sag2",
    "sag2.py:421:match_query",
    "sag2.py:418:repair_names",
    "sag2.py:411:replace",
)
# A `KeyError` from the driver's own materialisation lookup, not from
# `repair_names` (`seed["jev_score"]`, `sag2.py:606`).
MATERIALISED_KEY_ERROR = identity(
    "key_error", "'jev_score'", "sag2.py:958:search_sag2", "sag2.py:606:expansion_terms"
)
HOP_GUARD = identity(
    "ValueError", judge_reference.HOP_GUARD_MESSAGE, judge_reference.HOP_GUARD_FRAME
)
# The hop guard's message, synthesised at an unrelated `sag2.py` site: the
# text alone is not the anchor.
SYNTHETIC_HOP_GUARD = identity(
    "ValueError", judge_reference.HOP_GUARD_MESSAGE, "sag2.py:606:expansion_terms"
)
# A real FTS5 parser refusal: `has_match` executes the `MATCH` (`sag2.py:446`).
FTS5_COLUMN_FILTER = identity("sqlite", "no such column: a", "sag2.py:446:has_match")
FTS5_SPECIAL_QUERY = identity(
    "sqlite", "unknown special query:", "sag2.py:446:has_match"
)
# The message a plain schema error also carries, from sites that run no `MATCH`
# (`SELECT nope FROM chunks`).
SCHEMA_COLUMN_ERROR = identity(
    "sqlite", "no such column: id", "sag2.py:954:search_sag2"
)
SCHEMA_COLUMN_IN_SNAPSHOT = identity(
    "sqlite",
    "no such column: nope",
    "sag2.py:964:search_sag2",
    "sag2.py:461:retrieve",
    "sag2.py:527:_retrieve_snapshot",
)
UNRELATED_SQLITE = identity(
    "sqlite", "database is locked", "sag2.py:446:has_match"
)


class ErrorClassificationTest(unittest.TestCase):
    """Only anchored, documented failures become comparable reference data.

    A matching exception class and message are not enough: the innermost
    `sag2.py` frame must be the site that raises that signature, otherwise the
    driver bug aborts the harness (`run.HARNESS_ERRORS` -> exit 3) instead of
    reading as a two-sided failure.
    """

    def record_for(self, error: BaseException) -> dict:
        class FakeJevClient:
            """The class `object.__new__` needs; `score` is never reached."""

            async def score(self, *args, **kwargs):  # pragma: no cover
                raise AssertionError("the failing search never scores")

        sag2 = mock.Mock()
        sag2.JevClient = FakeJevClient
        sag2.search_sag2.side_effect = error
        return judge_reference._record(
            sag2,
            mock.Mock(),
            "q0",
            "query",
            {"candidate_k": 100, "seed_k": 10, "expansion_term_limit": 20},
            2,
        )

    def test_the_documented_signatures_are_anchored(self):
        for signature in (
            HOP_GUARD,
            REPAIR_REFUSAL,
            MATCH_REFUSAL,
            FTS5_COLUMN_FILTER,
            FTS5_SPECIAL_QUERY,
        ):
            with self.subTest(signature=signature):
                self.assertTrue(judge_reference.is_documented_failure(signature))

    def test_a_signature_without_its_site_is_a_driver_bug(self):
        for signature in (
            MATERIALISED_KEY_ERROR,
            SCHEMA_COLUMN_ERROR,
            SCHEMA_COLUMN_IN_SNAPSHOT,
            UNRELATED_SQLITE,
            identity(
                "key_error",
                "7",
                "sag2.py:418:repair_names",
                "sag2.py:411:replace",
            ),
            identity("ValueError", "boom"),
            identity("ValueError", judge_reference.HOP_GUARD_MESSAGE),
            SYNTHETIC_HOP_GUARD,
            identity("TypeError", "boom", "sag2.py:446:has_match"),
        ):
            with self.subTest(signature=signature):
                self.assertFalse(judge_reference.is_documented_failure(signature))

    def test_an_undocumented_value_error_is_a_driver_bug(self):
        with self.assertRaises(judge_reference.DriverBug):
            self.record_for(ValueError("boom"))

    def test_the_driver_bug_is_the_exit_three_route(self):
        self.assertIn(judge_reference.DriverBug, run.HARNESS_ERRORS)

    def test_the_documented_hop_guard_error_is_recorded(self):
        # The real raise sites are the hop guard's own frame; the recorded
        # identity must carry that anchor.
        with mock.patch.object(
            judge_reference.query_reference,
            "error_identity",
            return_value=dict(HOP_GUARD),
        ):
            record = self.record_for(ValueError(judge_reference.HOP_GUARD_MESSAGE))

        self.assertEqual("ValueError", record["error"]["class"])
        self.assertEqual(
            [judge_reference.HOP_GUARD_FRAME], record["error"]["call_path"]
        )

    def test_a_hop_guard_message_from_an_unrelated_frame_is_a_driver_bug(self):
        # Synthesising the exact hop-guard text at another `sag2.py` site must
        # not classify as comparable data: the frame is the anchor, so this
        # message from anywhere else is the driver's bug.
        with mock.patch.object(
            judge_reference.query_reference,
            "error_identity",
            return_value=dict(SYNTHETIC_HOP_GUARD),
        ), self.assertRaises(judge_reference.DriverBug):
            self.record_for(ValueError(judge_reference.HOP_GUARD_MESSAGE))

    def test_a_direct_materialisation_key_error_is_a_driver_bug(self):
        # Dropping the carried marker makes the driver's own
        # `expansion_terms` lookup (`seed["jev_score"]`) raise; no
        # `repair_names` frame means it is the materialisation bug, not a
        # documented refusal.
        with self.assertRaises(judge_reference.DriverBug):
            self.record_for(KeyError("jev_score"))

    def test_an_int_keyed_key_error_is_a_driver_bug(self):
        # `repair_names`' documented refusal key is a quoted string; a bare
        # integer key is the unrelated materialisation `KeyError`.
        with self.assertRaises(judge_reference.DriverBug):
            self.record_for(KeyError(7))

    def test_a_parser_message_without_the_match_frame_is_a_driver_bug(self):
        # A real FTS5 refusal, but the traceback carries no `sag2.py` frame
        # that executes `MATCH`: message text alone must not classify a
        # schema/IO error as comparable data.
        with self.assertRaises(judge_reference.DriverBug):
            self.record_for(fts5_expression_error())

    def test_a_documented_failure_records_its_frames(self):
        # The reference dump carries the anchor that classified the error, so a
        # reviewer can tell which `sag2.py` site refused the query.
        with mock.patch.object(
            judge_reference.query_reference,
            "error_identity",
            return_value=dict(REPAIR_REFUSAL),
        ):
            record = self.record_for(KeyError("i̇stanbul"))

        self.assertEqual(
            REPAIR_REFUSAL["call_path"], record["error"]["call_path"]
        )
        self.assertEqual(
            "search_sag2 raised a documented search error", record["error"]["reason"]
        )


class ParseTest(unittest.TestCase):
    def test_a_round_row_out_of_order_is_refused(self):
        # The round rows are hop-keyed like the trace is position-keyed; a
        # dropped or duplicated round must be a parse failure, not a shorter
        # list that happens to compare.
        text = "\n".join(
            [
                "# judge parity",
                "# context none",
                "# corpus_fingerprint " + "0" * 64,
                "# max_hops 0",
                "# candidate_k 100",
                "# seed_k 10",
                "# expansion_term_limit 20",
                "q0\tjudge.pool.ids\t1\t[1]",
            ]
        )
        with self.assertRaises(judge_port.PortError):
            judge_port.parse(text, {"q0": "query"})

    def test_a_trace_row_of_the_wrong_kind_is_refused(self):
        text = "\n".join(
            [
                "# judge parity",
                "# context none",
                "# corpus_fingerprint " + "0" * 64,
                "# max_hops 0",
                "# candidate_k 100",
                "# seed_k 10",
                "# expansion_term_limit 20",
                'q0\ttrace.judge\t0\t{"stage":"bm25"}',
            ]
        )
        with self.assertRaises(judge_port.PortError):
            judge_port.parse(text, {"q0": "query"})

    def test_a_missing_header_key_is_refused(self):
        with self.assertRaises(judge_port.PortError):
            judge_port.parse('q0\talgorithm\tSAG2', {"q0": "query"})

    def test_a_full_row_set_round_trips(self):
        record = reference_record()

        parsed = judge_port.parse("\n".join(dump_rows(record)), {"q0": record["query"]})

        self.assertEqual("0" * 64, parsed["meta"]["corpus_fingerprint"])
        self.assertEqual([], divergences({"q0": record}, parsed["queries"]))

    def test_a_state_with_unicode_line_separators_round_trips(self):
        # U+0085, U+2028 and U+2029 are legal JSON string content and
        # `compact_json` leaves them literal, while Python's `splitlines()`
        # breaks on all three.  A state carrying them must therefore survive
        # the row split on `"\n"` only.
        state = (
            '{"original_question":"q","previously_retrieved_evidence":[],'
            '"previous_decisions":["x\u0085y\u2028z\u2029w",'
            '{"a":"\u2028"}],"history_note":"n"}'
        )
        record = reference_record()
        record["payloads"] = [payload_record(state=state)]
        text = "\n".join(dump_rows(record))
        for character in ("\u0085", "\u2028", "\u2029"):
            self.assertIn(character, text)

        parsed = judge_port.parse(text, {"q0": record["query"]})

        self.assertEqual(state, parsed["queries"]["q0"]["payloads"][0]["state"])
        self.assertEqual([], divergences({"q0": record}, parsed["queries"]))


if __name__ == "__main__":
    unittest.main()
