#!/usr/bin/env python3
"""Mutation and validation tests for the committed golden and `ci_check.py`.

Run with `python3 tools/differential/test_ci_check.py`.

The tests drive the real checker against the real committed golden, with the
port surfaces faked from that golden.  No binary, reference checkout or
reference dependency is needed: the surfaces are values, so the tests fail if
the checker stops naming a difference, starts tolerating a broken golden, or
lets a manifest selector delete a committed stage.

Coverage:

* three stage mutations (build chunks swapped, one `hop0` score +1 ULP, a
  retrieval term list reversed) → exit 1 with the named item;
* every run selector (query limits, judge hops, result qids, judge
  configurations, rejection probes, coverage selectors, worker pin) dropped,
  altered or extended → exit 3 naming the selector;
* the `selectors_sha256` digest, the corpus row/byte counts, the recorded
  provenance, a malformed payload and a malformed manifest shape → exit 3;
* the rejection probes: only exit 3 with the documented message and no index
  content is a rejection; 0, 2, 101, a chunks table, a metadata row and a
  missing message are each named divergences;
* the corpus coverage guards, the vacuity guard, the judge-hop exemptions and
  the search-cap binding guard.
"""

from __future__ import annotations

import copy
import io
import json
import math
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
import compare_judge  # noqa: E402
import compare_query  # noqa: E402

GOLDEN = HERE / "golden"


def completed(returncode: int = 0, stdout: str = "", stderr: str = "") -> types.SimpleNamespace:
    return types.SimpleNamespace(returncode=returncode, stdout=stdout, stderr=stderr)


class GoldenSurfaces:
    """The committed golden's surfaces, plus the fake port header values."""

    def __init__(self) -> None:
        self.golden = ci_check.load_golden(GOLDEN)
        self.configs = {entry["name"]: entry for entry in self.golden["judge_configs"]}

    def name_for_config(self, config: dict) -> str:
        for name, entry in self.configs.items():
            if entry["config"] == config:
                return name
        raise AssertionError(f"the golden has no configuration {config!r}")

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

    def judge(self, name: str, max_hops: int) -> dict:
        entry = self.configs[name]
        hop_entry = entry["hops"][str(max_hops)]
        return {
            "queries": copy.deepcopy(hop_entry["queries"]),
            "meta": {
                "judge": "parity",
                "corpus_fingerprint": self.golden["fingerprint"],
                "max_hops": str(max_hops),
                **{key: str(value) for key, value in entry["config"].items()},
            },
        }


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

    def judge_surface(bench, index, path, max_hops, config, texts, explicit_flags):
        name = surfaces.name_for_config(config)
        surface = judge_overrides.get((name, max_hops)) or surfaces.judge(name, max_hops)
        if (
            mutate is not None
            and mutate.get("stage") == "judge"
            and mutate.get("config") == name
            and max_hops == mutate.get("hop")
        ):
            mutate["apply"](surface["queries"])
        return surface

    if mutate is not None and mutate.get("stage") == "query":
        for limit in surfaces.golden["selectors"]["query_limits"]:
            surface = surfaces.query(limit, surfaces.golden["selectors"]["query_max_hops"])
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


def record_for(surfaces: GoldenSurfaces, name: str, hop: int, qid: str) -> dict:
    return surfaces.configs[name]["hops"][str(hop)]["queries"][qid]


class MutationTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.surfaces = GoldenSurfaces()

    def test_identical_surfaces_exit_zero(self) -> None:
        code, output = run_main(GOLDEN, self.surfaces)
        self.assertEqual(0, code, output)
        self.assertIn("differential-golden: OK", output)
        self.assertNotIn("REFERENCE-SIDE", output)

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
        for name in self.surfaces.configs:
            for hop in self.surfaces.configs[name]["hops"]:
                try:
                    first_term_scores(self.surfaces.configs[name]["hops"][hop]["queries"])
                except AssertionError:
                    continue
                code, output = run_main(
                    GOLDEN,
                    self.surfaces,
                    {"stage": "judge", "config": name, "hop": int(hop), "apply": lambda q: first_term_scores(q).reverse()},
                )
                self.assertEqual(1, code)
                self.assertIn("DIVERGENCE judge.trace.retrieval.term_scores", output)
                return
        self.fail("the golden judge set has no multi-term retrieval trace")

    def test_the_defaults_record_is_replayed_without_flags(self) -> None:
        """The `defaults` configuration must let the port's own defaults bind."""
        seen = {}

        def judge_surface(bench, index, path, max_hops, config, texts, explicit_flags):
            name = self.surfaces.name_for_config(config)
            seen[name] = explicit_flags
            return self.surfaces.judge(name, max_hops)

        with mock.patch.object(ci_check, "build_index", return_value=completed()), mock.patch.object(
            ci_check, "build_surface", return_value=self.surfaces.build()
        ), mock.patch.object(
            ci_check, "query_surface", side_effect=lambda *a, **k: self.surfaces.query(a[3], a[4])
        ), mock.patch.object(
            ci_check, "judge_surface", side_effect=judge_surface
        ), mock.patch.object(
            ci_check, "check_rejections", return_value=[]
        ), redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            code = ci_check.main(
                ["--golden", str(GOLDEN), "--cli", sys.executable, "--bench", sys.executable]
            )
        self.assertEqual(0, code)
        self.assertEqual({"pinned": True, "defaults": False}, seen)


class GoldenValidationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.work = Path(tempfile.mkdtemp(prefix="sag2-golden-test-"))
        self.addCleanup(shutil.rmtree, self.work, True)

    def copy_golden(self) -> Path:
        target = Path(tempfile.mkdtemp(dir=self.work, prefix="copy-")) / "golden"
        shutil.copytree(GOLDEN, target)
        return target

    def rehash(self, golden: Path) -> None:
        """Re-pin every listed file's bytes/sha256 (the selector block stays)."""
        manifest_path = golden / "manifest.json"
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        for entry in manifest["files"]:
            data = (golden / entry["path"]).read_bytes()
            entry["bytes"] = len(data)
            entry["sha256"] = ci_check.sha256(data)
        manifest_path.write_text(json.dumps(manifest), encoding="utf-8")

    def run_golden(self, golden: Path) -> tuple[int, str]:
        output = io.StringIO()
        with redirect_stderr(output), redirect_stdout(output):
            code = ci_check.main(
                ["--golden", str(golden), "--cli", sys.executable, "--bench", sys.executable]
            )
        return code, output.getvalue()

    def mutate(self, edit, rehash: bool = False, resync_digest: bool = False) -> tuple[int, str]:
        golden = self.copy_golden()
        manifest_path = golden / "manifest.json"
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        edit(manifest, golden)
        if resync_digest:
            manifest["selectors_sha256"] = ci_check.selectors_digest(manifest["selectors"])
        manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
        if rehash:
            self.rehash(golden)
        return self.run_golden(golden)

    # -- selectors: missing, altered and extra entries are all exit 3 -------

    def assert_refused(self, code: int, output: str, field: str) -> None:
        self.assertEqual(3, code, output)
        self.assertIn("GOLDEN", output)
        self.assertIn(field, output)

    def test_query_limits_drop_and_alter_exit_three(self) -> None:
        for edit in (
            lambda m, g: m["selectors"].__setitem__("query_limits", [100]),
            lambda m, g: m["selectors"].__setitem__("query_limits", [100, 1, 7]),
            lambda m, g: m["selectors"].__setitem__("query_limits", [1]),
        ):
            with self.subTest(edit=edit):
                code, output = self.mutate(edit, resync_digest=True)
                self.assert_refused(code, output, "selectors.query_limits")

    def test_a_dropped_limit_still_exit_three_without_the_digest(self) -> None:
        code, output = self.mutate(
            lambda m, g: m["selectors"].__setitem__("query_limits", [100])
        )
        self.assert_refused(code, output, "selectors_sha256")

    def test_judge_hops_drop_and_extra_exit_three(self) -> None:
        for hops in ([0, 1], [0], [0, 1, 2, 3]):
            with self.subTest(hops=hops):
                code, output = self.mutate(
                    lambda m, g, hops=hops: m["selectors"].__setitem__("judge_max_hops", hops),
                    resync_digest=True,
                )
                self.assert_refused(code, output, "selectors.judge_max_hops")

    def test_result_qids_drop_and_extra_exit_three(self) -> None:
        for qids in (["q0", "q1", "q2", "q6", "q8", "q9"], ["q0", "q1", "q2", "q6", "q8", "q9", "q10", "q3"]):
            with self.subTest(qids=qids):
                code, output = self.mutate(
                    lambda m, g, qids=qids: m["selectors"].__setitem__("result_qids", qids),
                    resync_digest=True,
                )
                self.assert_refused(code, output, "selectors.result_qids")

    def test_judge_configs_alter_drop_and_extra_exit_three(self) -> None:
        def alter(manifest, golden):
            manifest["selectors"]["judge_configs"][0]["config"]["candidate_k"] = 9

        def drop(manifest, golden):
            manifest["selectors"]["judge_configs"] = manifest["selectors"]["judge_configs"][:1]

        def extra(manifest, golden):
            manifest["selectors"]["judge_configs"].append(
                {
                    "name": "extra",
                    "config": {"candidate_k": 5, "seed_k": 2, "expansion_term_limit": 2},
                    "qids": ["q0"],
                    "explicit_flags": True,
                }
            )

        for edit in (alter, drop, extra):
            with self.subTest(edit=edit.__name__):
                code, output = self.mutate(edit, resync_digest=True)
                self.assert_refused(code, output, "selectors.judge_configs")

    def test_query_max_hops_alter_exits_three(self) -> None:
        code, output = self.mutate(
            lambda m, g: m["selectors"].__setitem__("query_max_hops", 0),
            resync_digest=True,
        )
        self.assert_refused(code, output, "selectors.query_max_hops")

    def test_judge_config_fields_alter_exit_three(self) -> None:
        def qids(manifest, golden):
            manifest["selectors"]["judge_configs"][1]["qids"] = ["q0"]

        def flags(manifest, golden):
            manifest["selectors"]["judge_configs"][1]["explicit_flags"] = True

        for edit in (qids, flags):
            with self.subTest(edit=edit.__name__):
                code, output = self.mutate(edit, resync_digest=True)
                self.assert_refused(code, output, "selectors.judge_configs")

    def test_rejection_message_alter_exits_three(self) -> None:
        code, output = self.mutate(
            lambda m, g: m["selectors"]["rejections"].__setitem__("message", "other"),
            resync_digest=True,
        )
        self.assert_refused(code, output, "selectors.rejections")

    def test_rejection_probes_drop_and_extra_exit_three(self) -> None:
        def drop(manifest, golden):
            manifest["selectors"]["rejections"]["names"] = ["empty-title"]

        def extra(manifest, golden):
            manifest["selectors"]["rejections"]["names"] = list(
                ci_check.EXPECTED_REJECTION_NAMES
            ) + ["extra-probe"]

        for edit in (drop, extra):
            with self.subTest(edit=edit.__name__):
                code, output = self.mutate(edit, resync_digest=True)
                self.assert_refused(code, output, "selectors.rejections")

    def test_coverage_selectors_alter_exits_three(self) -> None:
        cases = (
            lambda m, g: m["selectors"]["coverage"].__setitem__(
                "isalnum_codepoints", ["U+A7DC"]
            ),
            lambda m, g: m["selectors"]["coverage"].__setitem__("requires_null_path", False),
        )
        for edit in cases:
            with self.subTest(edit=edit):
                code, output = self.mutate(edit, resync_digest=True)
                self.assert_refused(code, output, "selectors.coverage")

    def test_worker_pin_alter_exits_three(self) -> None:
        code, output = self.mutate(
            lambda m, g: m["selectors"].__setitem__("index_workers", 8),
            resync_digest=True,
        )
        self.assert_refused(code, output, "selectors.index_workers")

    # -- provenance and counts ---------------------------------------------

    def test_corpus_counts_are_recomputed(self) -> None:
        for key in ("corpus_documents", "corpus_bytes"):
            with self.subTest(key=key):
                code, output = self.mutate(
                    lambda m, g, key=key: m.__setitem__(key, m[key] + 1)
                )
                self.assert_refused(code, output, key)

    def test_environment_is_validated(self) -> None:
        cases = (
            (lambda m, g: m["environment"].pop("jieba"), "jieba"),
            (lambda m, g: m["environment"].__setitem__("python", "9.9.9"), "python"),
            (lambda m, g: m["environment"].__setitem__("unicode", "99.0.0"), "unicode"),
            (
                lambda m, g: m["environment"]["reference"].__setitem__(
                    "sag2_py_sha256", "not-a-sha"
                ),
                "sag2_py_sha256",
            ),
        )
        for edit, field in cases:
            with self.subTest(field=field):
                code, output = self.mutate(edit)
                self.assert_refused(code, output, field)

    def test_classes_block_is_validated(self) -> None:
        code, output = self.mutate(
            lambda m, g: m["classes"]["isalnum"].__setitem__("codepoints", ["U+A7DC"])
        )
        self.assert_refused(code, output, "codepoints")

    # -- malformed manifest / payload shapes --------------------------------

    def test_malformed_selectors_exit_three(self) -> None:
        code, output = self.mutate(lambda m, g: m.__setitem__("selectors", []))
        self.assert_refused(code, output, "selectors")

    def test_malformed_file_entry_exits_three(self) -> None:
        def edit(manifest, golden):
            manifest["files"][0]["bytes"] = "7144"

        code, output = self.mutate(edit)
        self.assert_refused(code, output, "byte count")

    def test_an_unparsable_payload_exits_three(self) -> None:
        def edit(manifest, golden):
            (golden / "reference" / "query.json").write_text("{not json", encoding="utf-8")

        code, output = self.mutate(edit, rehash=True)
        self.assert_refused(code, output, "reference/query.json")

    def test_a_payload_of_the_wrong_shape_exits_three(self) -> None:
        def edit(manifest, golden):
            (golden / "reference" / "build.json").write_text("[]\n", encoding="utf-8")

        code, output = self.mutate(edit, rehash=True)
        self.assert_refused(code, output, "reference/build.json")

    def test_an_extra_golden_file_exits_three(self) -> None:
        golden = self.copy_golden()
        (golden / "notes.txt").write_text("stale\n", encoding="utf-8")
        code, output = self.run_golden(golden)
        self.assert_refused(code, output, "notes.txt")

    def test_a_corrupt_sha256_exits_three(self) -> None:
        code, output = self.mutate(
            lambda m, g: m["files"][0].__setitem__("sha256", "0" * 64)
        )
        self.assert_refused(code, output, "sha256")

    def test_a_missing_item_exits_three(self) -> None:
        golden = self.copy_golden()
        (golden / "reference" / "query.json").unlink()
        code, output = self.run_golden(golden)
        self.assert_refused(code, output, "missing the item reference/query.json")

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


class CoverageGuardTest(unittest.TestCase):
    def test_an_isalnum_codepoint_is_required(self) -> None:
        rows = [{"title": "plain", "text": "plain text"}]
        coverage = {"isalnum_codepoints": ["U+A7DC"], "requires_null_path": False}
        with self.assertRaises(ci_check.GoldenError) as raised:
            ci_check.check_coverage(rows, coverage)
        self.assertIn("U+A7DC", str(raised.exception))

    def test_a_null_path_row_is_required(self) -> None:
        rows = [{"title": "x \ua7dc", "text": "\U000105c0"}]
        coverage = {"isalnum_codepoints": ["U+A7DC", "U+105C0"], "requires_null_path": True}
        with self.assertRaises(ci_check.GoldenError) as raised:
            ci_check.check_coverage(rows, coverage)
        self.assertIn("path: null", str(raised.exception))
        rows.append({"title": "null", "text": "body", "path": None})
        ci_check.check_coverage(rows, coverage)

    def test_an_empty_coverage_selection_is_refused(self) -> None:
        with self.assertRaises(ci_check.GoldenError):
            ci_check.check_coverage([{"title": "x", "text": "y"}], {"isalnum_codepoints": []})


class VacuityTest(unittest.TestCase):
    def test_a_stage_that_compared_nothing_is_refused(self) -> None:
        with self.assertRaises(ci_check.GoldenError) as raised:
            ci_check.refuse_vacuous("query", compare_query.Coverage().missing())
        self.assertIn("vacuous", str(raised.exception))
        ci_check.refuse_vacuous("judge", {})

    def test_the_judge_exemptions_follow_the_recorded_hops(self) -> None:
        shallow = ci_check.exemption_set({0})
        self.assertIn(compare_judge.EVIDENCE_RECORDS, shallow)
        self.assertIn(compare_judge.retrieval_item("terms"), shallow)
        self.assertEqual(set(), ci_check.exemption_set({0, 1, 2}))


class BindingTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.surfaces = GoldenSurfaces()

    def test_the_defaults_record_binds_the_search_caps(self) -> None:
        counts = ci_check.check_bindings(self.surfaces.golden)
        self.assertGreaterEqual(counts["hop0"], ci_check.MIN_HOP0_HITS)
        self.assertGreater(counts["hop2"], ci_check.HOP2_INCOMING_CAP)
        self.assertEqual(ci_check.HOP2_INCOMING_CAP, counts["kept"])
        self.assertGreater(counts["final"], 10)

    def test_a_narrowed_defaults_record_is_refused(self) -> None:
        golden = copy.deepcopy(self.surfaces.golden)
        record = next(
            entry
            for entry in golden["judge_configs"]
            if entry["name"] == ci_check.BINDING_CONFIG
        )["hops"]["2"]["queries"][ci_check.BINDING_QID]
        record["baseline"] = record["baseline"][:10]
        with self.assertRaises(ci_check.GoldenError) as raised:
            ci_check.check_bindings(golden)
        self.assertIn("hop0", str(raised.exception))

        golden = copy.deepcopy(self.surfaces.golden)
        record = next(
            entry
            for entry in golden["judge_configs"]
            if entry["name"] == ci_check.BINDING_CONFIG
        )["hops"]["2"]["queries"][ci_check.BINDING_QID]
        for entry in record["trace"]:
            if entry["kind"] == "retrieval" and entry["record"]["hop"] == 2:
                entry["record"]["count"] = ci_check.HOP2_INCOMING_CAP
        with self.assertRaises(ci_check.GoldenError) as raised:
            ci_check.check_bindings(golden)
        self.assertIn("hop2", str(raised.exception))


class RejectionTest(unittest.TestCase):
    def setUp(self) -> None:
        self.work = Path(tempfile.mkdtemp(prefix="sag2-rejection-test-"))
        self.addCleanup(shutil.rmtree, self.work, True)
        self.golden = {
            "selectors": {"index_workers": 4},
            "rejections": {
                "message": ci_check.EXPECTED_REJECTION_MESSAGE,
                "rows": [
                    {"name": name, "row": {"title": "", "text": "body"}}
                    for name in ci_check.EXPECTED_REJECTION_NAMES
                ],
            },
        }

    def run_probe(
        self,
        returncode: int,
        stdout: str = "",
        tables=("metadata",),
        metadata_rows: int = 0,
    ) -> list[dict]:
        state = {"tables": list(tables) if tables is not None else None, "metadata_rows": metadata_rows}
        with mock.patch.object(
            ci_check, "build_index", return_value=completed(returncode, stdout)
        ), mock.patch.object(ci_check, "index_content", return_value=state):
            return ci_check.check_rejections(self.golden, Path(sys.executable), self.work)

    def test_the_documented_rejection_is_accepted(self) -> None:
        self.assertEqual([], self.run_probe(3, ci_check.EXPECTED_REJECTION_MESSAGE))

    def test_every_other_exit_is_a_named_divergence(self) -> None:
        for code in (0, 2, 101):
            with self.subTest(code=code):
                divergences = self.run_probe(code, ci_check.EXPECTED_REJECTION_MESSAGE)
                self.assertEqual(len(ci_check.EXPECTED_REJECTION_NAMES), len(divergences))
                self.assertIn("build.rejection.empty-title", [d["item"] for d in divergences])

    def test_a_written_index_is_a_divergence(self) -> None:
        for state in (
            {"tables": ("metadata", "chunks"), "metadata_rows": 0},
            {"tables": ("metadata",), "metadata_rows": 3},
            {"tables": None, "metadata_rows": None},
        ):
            with self.subTest(state=state):
                divergences = self.run_probe(
                    3,
                    ci_check.EXPECTED_REJECTION_MESSAGE,
                    tables=state["tables"],
                    metadata_rows=state["metadata_rows"],
                )
                self.assertEqual(len(ci_check.EXPECTED_REJECTION_NAMES), len(divergences), state)

    def test_a_missing_message_is_a_divergence(self) -> None:
        divergences = self.run_probe(3, "another failure")
        self.assertEqual(len(ci_check.EXPECTED_REJECTION_NAMES), len(divergences))

    def test_a_probe_that_did_not_run_is_a_golden_error(self) -> None:
        self.golden["rejections"]["rows"] = self.golden["rejections"]["rows"][:1]
        with self.assertRaises(ci_check.GoldenError) as raised:
            self.run_probe(3, ci_check.EXPECTED_REJECTION_MESSAGE)
        self.assertIn("rejection probes that ran", str(raised.exception))


class DependencyTest(unittest.TestCase):
    def test_the_checker_imports_no_reference_dependency(self) -> None:
        for module in ("jieba", "regex", "sag2_rank", "pyuca"):
            self.assertNotIn(module, sys.modules, f"ci_check must not import {module}")


if __name__ == "__main__":
    unittest.main()
