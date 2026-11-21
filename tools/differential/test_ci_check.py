#!/usr/bin/env python3
"""Mutation tests for the committed golden and `ci_check.py`.

Run with `python3 tools/differential/test_ci_check.py`.

The tests drive the real checker against the real committed golden, with the
port surfaces faked from that golden.  Each mutation must be named by the
comparator and turn the process status into 1; a corrupt sha256 and a missing
golden item must be refused with status 3.  No binary, reference checkout or
reference dependency is needed: the surfaces are values, so the tests fail if
the checker stops naming a difference or starts tolerating a broken golden.

Mutations cover one injected change per stage:

* build — two chunk rows swapped (`chunks[0].id`);
* query — one `hop0` score moved by one ULP (`query.hop0.scores`);
* judge — a retrieval trace's term list reversed
  (`judge.trace.retrieval.term_scores`).
"""

from __future__ import annotations

import copy
import io
import json
import math
import os
import shutil
import sys
import tempfile
import types
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import ci_check  # noqa: E402  - local module after the path insert

GOLDEN = HERE / "golden"


class GoldenSurfaces:
    """The committed golden's surfaces, plus the fake port header values."""

    def __init__(self) -> None:
        self.golden = ci_check.load_golden(GOLDEN)

    def build(self) -> dict:
        return copy.deepcopy(self.golden["build"])

    def query(self, limit: int, max_hops: int) -> dict:
        entry = self.golden["query"][str(limit)]
        environment = entry["environment"]
        return {
            "queries": copy.deepcopy(entry["queries"]),
            "meta": {
                "limit": str(limit),
                "max_hops": str(max_hops),
                "seed_k": str(environment["seed_k"]),
                "expansion_term_limit": str(environment["expansion_term_limit"]),
            },
        }

    def judge(self, max_hops: int, config: dict) -> dict:
        entry = self.golden["judge"]["hops"][str(max_hops)]
        return {
            "queries": copy.deepcopy(entry["queries"]),
            "meta": {
                "judge": "parity",
                "corpus_fingerprint": self.golden["fingerprint"],
                "max_hops": str(max_hops),
                **{key: str(value) for key, value in config.items()},
            },
        }


def completed(returncode: int = 0) -> types.SimpleNamespace:
    return types.SimpleNamespace(returncode=returncode, stdout="", stderr="")


def run_main(golden: Path, surfaces: GoldenSurfaces, mutate=None) -> tuple[int, str]:
    """`main` with faked port surfaces and no rejection builds."""
    build = surfaces.build()
    if mutate is not None and mutate.get("stage") == "build":
        mutate["apply"](build)
    query_overrides = {}
    judge_overrides = {}

    def build_surface(cli, index, queries):
        return build

    def query_surface(bench, index, path, limit, max_hops, texts):
        return query_overrides.get(limit) or surfaces.query(limit, max_hops)

    def judge_surface(bench, index, path, max_hops, config, texts):
        surface = judge_overrides.get(max_hops) or surfaces.judge(max_hops, config)
        if mutate is not None and mutate.get("stage") == "judge" and max_hops == mutate.get("hop"):
            mutate["apply"](surface["queries"])
        return surface

    if mutate is not None and mutate.get("stage") == "query":
        for limit in surfaces.golden["parameters"]["query_limits"]:
            surface = surfaces.query(limit, surfaces.golden["parameters"]["query_max_hops"])
            mutate["apply"](surface["queries"])
            query_overrides[limit] = surface

    output = io.StringIO()
    with mock.patch.object(ci_check, "build_index", return_value=completed()), mock.patch.object(
        ci_check, "build_surface", side_effect=build_surface
    ), mock.patch.object(
        ci_check, "query_surface", side_effect=query_surface
    ), mock.patch.object(
        ci_check, "judge_surface", side_effect=judge_surface
    ), mock.patch.object(
        ci_check, "check_rejections", return_value=[]
    ), redirect_stdout(output), redirect_stderr(output):
        code = ci_check.main(
            ["--golden", str(golden), "--cli", sys.executable, "--bench", sys.executable]
        )
    return code, output.getvalue()


def first_hop0(queries: dict) -> dict:
    for record in queries.values():
        if record["hop0"]:
            return record
    raise AssertionError("the golden query set has no hop0 rows")


def first_term_scores(queries: dict) -> list:
    for record in queries.values():
        for entry in record.get("trace", []):
            if entry["kind"] == "retrieval" and len(entry["record"].get("term_scores", [])) > 1:
                return entry["record"]["term_scores"]
    raise AssertionError("the golden judge set has no multi-term retrieval trace")


class MutationTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.surfaces = GoldenSurfaces()

    def test_identical_surfaces_exit_zero(self) -> None:
        code, output = run_main(GOLDEN, self.surfaces)
        self.assertEqual(0, code, output)
        self.assertIn("differential-golden: OK", output)

    def test_swapped_chunks_are_named(self) -> None:
        def mutate(build):
            build["chunks"][0], build["chunks"][1] = build["chunks"][1], build["chunks"][0]

        code, output = run_main(GOLDEN, self.surfaces, {"stage": "build", "apply": mutate})
        self.assertEqual(1, code)
        self.assertIn("DIVERGENCE chunks[0].id", output)

    def test_one_ulp_hop0_score_is_named(self) -> None:
        def mutate(queries):
            record = first_hop0(queries)
            record["hop0"][0]["score"] = math.nextafter(record["hop0"][0]["score"], math.inf)

        code, output = run_main(GOLDEN, self.surfaces, {"stage": "query", "apply": mutate})
        self.assertEqual(1, code)
        self.assertIn("DIVERGENCE query.hop0.scores", output)

    def test_reversed_judge_term_list_is_named(self) -> None:
        # The term list lives on one max_hops entry; choose the hop that has one.
        for hop in self.surfaces.golden["parameters"]["judge_max_hops"]:
            entry = self.surfaces.golden["judge"]["hops"][str(hop)]
            try:
                first_term_scores(entry["queries"])
            except AssertionError:
                continue
            break
        else:  # pragma: no cover - the committed golden always exercises it
            self.fail("the golden judge set has no multi-term retrieval trace")

        def mutate(queries):
            first_term_scores(queries).reverse()

        code, output = run_main(
            GOLDEN,
            self.surfaces,
            {"stage": "judge", "hop": hop, "apply": mutate},
        )
        self.assertEqual(1, code)
        self.assertIn("DIVERGENCE judge.trace.retrieval.term_scores", output)


class GoldenValidationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.work = Path(tempfile.mkdtemp(prefix="sag2-golden-test-"))
        self.addCleanup(shutil.rmtree, self.work, True)

    def copy_golden(self) -> Path:
        target = self.work / "golden"
        shutil.copytree(GOLDEN, target)
        return target

    def test_a_corrupt_sha256_exits_three(self) -> None:
        golden = self.copy_golden()
        manifest = json.loads((golden / "manifest.json").read_text(encoding="utf-8"))
        manifest["files"][0]["sha256"] = "0" * 64
        (golden / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")

        output = io.StringIO()
        with redirect_stderr(output), redirect_stdout(output):
            code = ci_check.main(
                ["--golden", str(golden), "--cli", sys.executable, "--bench", sys.executable]
            )
        self.assertEqual(3, code, output.getvalue())
        self.assertIn("GOLDEN", output.getvalue())
        self.assertIn("sha256", output.getvalue())

    def test_a_missing_item_exits_three(self) -> None:
        golden = self.copy_golden()
        (golden / "reference" / "query.json").unlink()

        output = io.StringIO()
        with redirect_stderr(output), redirect_stdout(output):
            code = ci_check.main(
                ["--golden", str(golden), "--cli", sys.executable, "--bench", sys.executable]
            )
        self.assertEqual(3, code, output.getvalue())
        self.assertIn("missing the item reference/query.json", output.getvalue())

    def test_a_missing_binary_exits_three(self) -> None:
        output = io.StringIO()
        with redirect_stderr(output), redirect_stdout(output):
            code = ci_check.main(
                [
                    "--golden",
                    str(GOLDEN),
                    "--cli",
                    str(self.work / "absent-cli"),
                    "--bench",
                    sys.executable,
                ]
            )
        self.assertEqual(3, code, output.getvalue())
        self.assertIn("sag2-cli is missing", output.getvalue())


class DependencyTest(unittest.TestCase):
    def test_the_checker_imports_no_reference_dependency(self) -> None:
        for module in ("jieba", "regex", "sag2_rank", "pyuca"):
            self.assertNotIn(module, sys.modules, f"ci_check must not import {module}")


if __name__ == "__main__":
    unittest.main()
