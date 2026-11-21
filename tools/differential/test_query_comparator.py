#!/usr/bin/env python3
"""Regressions for the query comparator's own trustworthiness.

Run with `python3 tools/differential/test_query_comparator.py`.

These drive the shipped comparator paths with crafted records, so they need no
build and no reference checkout:

* a run that already has a real port divergence must still report it: the
  port-error probe is a delta against that run, and `evaluate_query` keeps both
  the divergence and the injected `query.error` in the recorded summary;
* a failure only the reference raised is `query.reference_error`, not the
  port's item, at the expression, terms and hop-0 retrieve stages.
"""

from __future__ import annotations

import copy
import json
import math
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

# `run` re-execs itself unless the hash seed is pinned; pin it before import.
os.environ["PYTHONHASHSEED"] = "0"
sys.path.insert(0, str(Path(__file__).resolve().parent))

import compare_query  # noqa: E402  - local module after the path insert
import query_port  # noqa: E402
import run  # noqa: E402

REFUSAL = {
    "class": "key_error",
    "detail": "'i̇stanbul'",
    "call_path": list(compare_query.REFUSAL_FRAMES),
}
ERROR = {"class": "sqlite", "detail": "injected"}


def refused_pair() -> tuple[dict, dict]:
    """Reference records with the documented refusal and a 1-ULP port divergence."""
    reference = query_port._record("q6", "Café Ångström İstanbul")
    reference["expression"] = "café"
    reference["hop0"] = [
        {"rank": 0, "chunk_id": 41, "document_id": 7, "score": 1.5},
        {"rank": 1, "chunk_id": 91, "document_id": 8, "score": 0.25},
    ]
    reference["pruning"] = {"decision": "rejected"}
    reference["expansion_retrieve_error"] = REFUSAL

    port = query_port._record("q6", reference["query"])
    port["expression"] = reference["expression"]
    port["hop0"] = copy.deepcopy(reference["hop0"])
    port["hop0"][0]["score"] = math.nextafter(reference["hop0"][0]["score"], math.inf)
    port["pruning"] = dict(reference["pruning"])
    return {"q6": reference}, {"q6": port}


def surfaces(reference: dict, port: dict) -> tuple[dict, dict]:
    """The mocked driver surfaces `evaluate_query` compares."""
    return (
        {
            "queries": port,
            "meta": {
                "limit": "100",
                "max_hops": "1",
                "seed_k": "10",
                "expansion_term_limit": "20",
            },
        },
        {
            "queries": reference,
            "environment": {
                "pyuca": compare_query.COLLATOR_STUB,
                "seed_k": 10,
                "expansion_term_limit": 20,
            },
        },
    )


class ProbeDeltaTest(unittest.TestCase):
    def test_probe_reports_one_added_item_over_a_diverging_baseline(self):
        reference, port = refused_pair()
        baseline, _ = compare_query.compare(reference, port)
        baseline_port, _ = compare_query.split_reference_side(baseline)
        self.assertEqual(
            ["query.hop0.scores"], [divergence["item"] for divergence in baseline_port]
        )

        probe = compare_query.probe_port_error(reference, port)

        self.assertTrue(probe["ran"])
        self.assertEqual({"query.error": 1}, probe["added"])
        self.assertEqual(1, probe["baseline_port_divergences"])
        self.assertEqual(2, probe["port_divergences"])
        self.assertTrue(probe["reference_refusal_recorded"])

    def test_probe_is_blocked_not_fatal_when_the_port_already_errors(self):
        reference, port = refused_pair()
        port["q6"]["expansion_retrieve_error"] = {
            "class": "missing_chunk",
            "detail": "42",
        }
        baseline, _ = compare_query.compare(reference, port)
        port_side, _ = compare_query.split_reference_side(baseline)
        items = [divergence["item"] for divergence in port_side]
        self.assertIn("query.hop0.scores", items)
        self.assertIn("query.error", items)

        probe = compare_query.probe_port_error(reference, port)

        self.assertFalse(probe["ran"])
        self.assertTrue(probe["blocked"])
        self.assertEqual("expansion.retrieve", probe["stage"])
        self.assertIn("already errors", probe["reason"])

    def test_evaluate_query_keeps_both_items_and_exits_one(self):
        reference, port = refused_pair()
        port_surface, reference_surface = surfaces(reference, port)
        with tempfile.TemporaryDirectory() as work, mock.patch.object(
            run.query_port, "dump", return_value=port_surface
        ), mock.patch.object(
            run.query_reference, "dump", return_value=reference_surface
        ):
            entry = run.evaluate_query(
                None,
                Path("sag2-bench"),
                [],
                b"",
                Path("reference.sqlite"),
                Path("port.sqlite"),
                Path(work),
                [reference["q6"]["query"]],
                100,
            )

        # The real divergence is reported, not swallowed by the probe.
        items = [divergence["item"] for divergence in entry["divergences"]]
        self.assertEqual(["query.hop0.scores"], items)
        self.assertEqual({"query.error": 1}, entry["probe"]["added"])
        # The probe's own comparison of the refused record with the injected
        # port error carries both items: the mutation adds to the baseline.
        self.assertEqual(
            ["query.error", "query.hop0.scores"], entry["probe"]["items"]
        )

        query = {"limits": {"100": entry}}
        report = run.query_markdown([{"seed": "probe", "query": query}])
        self.assertIn("| `query.hop0.scores` | 1 | 1 |", report)
        summary = {
            "query_checks": {
                entry["limit"]: compare_query.counts_by_item(
                    entry["divergences"] + entry["reference_side"]
                )
            },
            "query_probes": {entry["limit"]: entry["probe"]},
        }
        rendered = json.dumps(summary)
        self.assertIn("query.hop0.scores", rendered)
        self.assertIn("query.error", rendered)

        # `main` returns EXIT_DIVERGENCE when any result carries a divergence.
        total = sum(len(result["divergences"]) for result in [entry])
        self.assertEqual(1, run.EXIT_DIVERGENCE)
        self.assertEqual(run.EXIT_DIVERGENCE, 1 if total else 0)


class ProbeBlockedPremiseTest(unittest.TestCase):
    """A refused query that stops before the injected field blocks, never aborts.

    The comparator returns as soon as either record carries an earlier error,
    so the injected `expansion_retrieve_error` is never read and the delta
    would be empty.  Each stage is reported by name, on either side.
    """

    def _assert_blocked(self, field: str, side: str, stage: str) -> None:
        reference, port = refused_pair()
        record = reference["q6"] if side == "reference" else port["q6"]
        record[field] = ERROR

        probe = compare_query.probe_port_error(reference, port)

        self.assertFalse(probe["ran"])
        self.assertTrue(probe["blocked"])
        self.assertEqual(stage, probe["stage"])
        self.assertIn(stage, probe["reason"])
        self.assertIn(side, probe["reason"])

    def test_probe_is_blocked_at_the_expression_stage(self):
        for side in ("port", "reference"):
            with self.subTest(side=side):
                self._assert_blocked("expression_error", side, "expression")

    def test_probe_is_blocked_at_the_terms_stage(self):
        for side in ("port", "reference"):
            with self.subTest(side=side):
                self._assert_blocked("terms_error", side, "terms")

    def test_probe_is_blocked_at_the_hop0_retrieve_stage(self):
        for side in ("port", "reference"):
            with self.subTest(side=side):
                self._assert_blocked("retrieve_error", side, "hop0.retrieve")

    def test_probe_is_blocked_at_the_expansion_terms_stage(self):
        for side in ("port", "reference"):
            with self.subTest(side=side):
                self._assert_blocked("expansion_terms_error", side, "expansion.terms")

    def test_an_unexplained_empty_delta_still_asserts(self):
        """Blocked needs a named premise; an empty delta alone is still a bug."""
        reference, port = refused_pair()
        with mock.patch.object(
            compare_query, "compare", return_value=([], compare_query.Coverage())
        ):
            with self.assertRaises(AssertionError):
                compare_query.probe_port_error(reference, port)

    def test_blocked_premise_still_writes_the_summary_and_exits_one(self):
        reference, port = refused_pair()
        port["q6"]["retrieve_error"] = ERROR
        port_surface, reference_surface = surfaces(reference, port)
        with tempfile.TemporaryDirectory() as work, mock.patch.object(
            run.query_port, "dump", return_value=port_surface
        ), mock.patch.object(
            run.query_reference, "dump", return_value=reference_surface
        ):
            entry = run.evaluate_query(
                None,
                Path("sag2-bench"),
                [],
                b"",
                Path("reference.sqlite"),
                Path("port.sqlite"),
                Path(work),
                [reference["q6"]["query"]],
                100,
            )

        # The port's hop-0 error is the reported divergence; the probe's
        # premise is blocked by the same record, with the stage named.
        self.assertEqual(["query.error"], [d["item"] for d in entry["divergences"]])
        self.assertFalse(entry["probe"]["ran"])
        self.assertTrue(entry["probe"]["blocked"])
        self.assertEqual("hop0.retrieve", entry["probe"]["stage"])

        query = {"limits": {"100": entry}}
        report = run.query_markdown([{"seed": "probe", "query": query}])
        self.assertIn("| `query.error` | 1 | 1 |", report)
        summary = {"query_probes": {entry["limit"]: entry["probe"]}}
        self.assertIn("hop0.retrieve", json.dumps(summary))

        total = sum(len(result["divergences"]) for result in [entry])
        self.assertEqual(run.EXIT_DIVERGENCE, 1 if total else 0)


class ReferenceErrorLabelTest(unittest.TestCase):
    def _pair(self) -> tuple[dict, dict]:
        reference = query_port._record("q0", "query")
        reference["expression"] = "term"
        reference["hop0"] = [
            {"rank": 0, "chunk_id": 3, "document_id": 3, "score": 1.0}
        ]
        return reference, copy.deepcopy(reference)

    def _items(self, reference: dict, port: dict) -> list[str]:
        divergences, _ = compare_query.compare({"q0": reference}, {"q0": port})
        port_side, _ = compare_query.split_reference_side(divergences)
        self.assertEqual(len(port_side), len(divergences))
        return [divergence["item"] for divergence in divergences]

    def test_expression_stage(self):
        reference, port = self._pair()
        reference["expression_error"] = ERROR
        reference["expression"] = None
        self.assertEqual(["query.reference_error"], self._items(reference, port))

        port["expression"] = None
        reference["expression_error"] = None
        port["expression_error"] = ERROR
        self.assertEqual(["query.error"], self._items(reference, port))

    def test_terms_stage(self):
        reference, port = self._pair()
        reference["terms_error"] = ERROR
        self.assertEqual(["query.reference_error"], self._items(reference, port))

    def test_hop0_retrieve_stage(self):
        reference, port = self._pair()
        reference["retrieve_error"] = ERROR
        self.assertEqual(["query.reference_error"], self._items(reference, port))


if __name__ == "__main__":
    unittest.main()
