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
import json
import math
import os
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


def divergences(reference: dict, port: dict) -> list[dict]:
    compared, _ = compare_judge.compare(reference, port)
    return compared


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


class ParseTest(unittest.TestCase):
    def test_a_trace_row_of_the_wrong_kind_is_refused(self):
        text = "\n".join(
            [
                "# judge parity",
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
        lines = [
            "# judge parity",
            "# corpus_fingerprint " + "0" * 64,
            "# max_hops 1",
            "# candidate_k 100",
            "# seed_k 10",
            "# expansion_term_limit 20",
        ]
        for entry in record["baseline"]:
            lines.append(
                f"q0\tbaseline\t{entry['rank']}\t{entry['id']}\t{entry['document_id']}"
            )
        for entry in record["candidates"]:
            lines.append(
                "q0\tcandidate\t{}\t{}\t{}\t{}\t{}\t{}\tnull".format(
                    entry["rank"],
                    entry["id"],
                    entry["document_id"],
                    entry["hop"],
                    repr(entry["jev_score"]),
                    repr(entry["fusion_score"]),
                )
            )
        for position, entry in enumerate(record["trace"]):
            item = "trace." + entry["kind"]
            lines.append(
                f"q0\t{item}\t{position}\t"
                f"{json.dumps(entry['record'], ensure_ascii=False, separators=(',', ':'))}"
            )
        usage = record["usage"]
        lines.append(
            "q0\tusage\t{}\t{}\t{}\t{}\t{}".format(
                usage["requests"],
                usage["judgments"],
                usage["input_tokens"],
                usage["output_tokens"],
                usage["batches"],
            )
        )
        lines.append(f"q0\talgorithm\t{record['algorithm']}")

        parsed = judge_port.parse("\n".join(lines), {"q0": record["query"]})

        self.assertEqual("0" * 64, parsed["meta"]["corpus_fingerprint"])
        self.assertEqual([], divergences({"q0": record}, parsed["queries"]))


if __name__ == "__main__":
    unittest.main()
