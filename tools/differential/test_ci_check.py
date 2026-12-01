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
  the search-cap binding guard;
* `reference.file_digest`, the harness's backport of `hashlib.file_digest`
  (3.11+): a name and a callable hash a binary file as `hashlib.sha256` does
  at every size around a `2**18`-byte chunk, and the backport is installed
  only where the interpreter lacks the function.
"""

from __future__ import annotations

import copy
import hashlib
import io
import json
import math
import shutil
import sys
import tempfile
import types
import unittest
from contextlib import ExitStack, redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import ci_check  # noqa: E402  - local module after the path insert
import compare_judge  # noqa: E402
import compare_query  # noqa: E402
import contexts  # noqa: E402
import directory_corpus  # noqa: E402
import reference  # noqa: E402

GOLDEN = HERE / "golden"


def completed(returncode: int = 0, stdout: str = "", stderr: str = "") -> types.SimpleNamespace:
    return types.SimpleNamespace(returncode=returncode, stdout=stdout, stderr=stderr)


class GoldenSurfaces:
    """The committed golden's surfaces, plus the fake port header values."""

    def __init__(self) -> None:
        self.golden = ci_check.load_golden(GOLDEN)
        self.configs = {entry["name"]: entry for entry in self.golden["judge_configs"]}
        self.context_stage = self.golden["context"]
        self.qid = self.context_stage["document"]["qid"]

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

    def context(self, name: str) -> dict:
        cell = next(cell for cell in self.context_stage["cells"] if cell["name"] == name)
        return {
            "queries": copy.deepcopy(cell["queries"]),
            "meta": {
                "judge": "parity",
                "context": "none",
                "corpus_fingerprint": self.golden["fingerprint"],
                "max_hops": str(cell["max_hops"]),
                **{
                    key: str(value)
                    for key, value in self.context_stage["document"]["config"].items()
                },
            },
        }

    def chain_lookup(self):
        """The lookup the chain's turn-1 derivation needs, from the committed
        evidence objects (the checker's index is faked away here).

        The evidence objects are the caller's full candidate objects, so their
        `chunks` columns are exactly the ones the derivation reads back; the
        loop's `hop`/`fusion_score`/`jev_score` are re-attached from the
        record, matching `contexts._returned_candidate`.
        """
        cell = next(
            cell for cell in self.context_stage["cells"] if cell["name"] == "chain"
        )
        rows = {
            entry["id"]: {
                column: entry[column] for column in contexts.CHUNK_COLUMNS
            }
            for entry in cell["context"]["evidence"]
        }

        def lookup(chunk_id):
            return dict(rows[chunk_id])

        lookup.ids = tuple(sorted(rows))
        lookup.heading = lambda chunk_id: rows[chunk_id]["heading"]
        return lookup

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

    def judge_surface(
        bench, index, path, max_hops, config, texts, explicit_flags, context=None
    ):
        if Path(path).name == "queries-context.tsv":
            # The context stage writes one query per cell; the cell is named by
            # its context file, and `none` is the cell without one.
            name = (
                "none"
                if context is None
                else Path(context).name[len("context-") : -len(".json")]
            )
            surface = surfaces.context(name)
            surface["meta"]["context"] = str(context) if context is not None else "none"
            if mutate is not None and mutate.get("stage") == "context" and mutate.get("name") == name:
                mutate["apply"](surface["queries"])
            return surface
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
        ci_check.contexts,
        "lookup_from_index",
        side_effect=lambda index: surfaces.chain_lookup(),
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


def context_state(queries: dict, qid: str, hop: int) -> tuple[dict, dict]:
    """One hop's payload and its parsed state."""
    payload = queries[qid]["payloads"][hop]
    return payload, json.loads(payload["state"])


def write_state(payload: dict, state: dict) -> None:
    """Replace a payload's state, recomputing the sha the port would emit."""
    text = json.dumps(state, ensure_ascii=False, separators=(",", ":"))
    payload["state"] = text
    payload["state_sha256"] = hashlib.sha256(text.encode("utf-8")).hexdigest()


def mixed_heading_cell(surfaces: GoldenSurfaces) -> tuple[str, int]:
    """The first cell/hop whose `candidate_heading` flags hold both values."""
    for cell in surfaces.context_stage["cells"]:
        record = cell["queries"][surfaces.qid]
        for hop, payload in enumerate(record["payloads"]):
            flags = payload["heading"]
            if len(flags) > 1 and any(flags) and not all(flags):
                return cell["name"], hop
    raise AssertionError("the golden has no mixed candidate_heading cell")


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

        def judge_surface(
            bench, index, path, max_hops, config, texts, explicit_flags, context=None
        ):
            if Path(path).name == "queries-context.tsv":
                name = (
                    "none"
                    if context is None
                    else Path(context).name[len("context-") : -len(".json")]
                )
                surface = self.surfaces.context(name)
                surface["meta"]["context"] = (
                    str(context) if context is not None else "none"
                )
                return surface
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
            ci_check.contexts,
            "lookup_from_index",
            side_effect=lambda index: self.surfaces.chain_lookup(),
        ), mock.patch.object(
            ci_check, "check_rejections", return_value=[]
        ), redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            code = ci_check.main(
                ["--golden", str(GOLDEN), "--cli", sys.executable, "--bench", sys.executable]
            )
        self.assertEqual(0, code)
        self.assertEqual({"pinned": True, "defaults": False}, seen)



    # -- the plans/context-parity.md §7 mutation battery --------------------
    #
    # Each probe injects one branch regression into the port's observed
    # payload (the checker sees the committed golden unchanged, so the load
    # guards pass) and requires exactly one exit-1 divergence naming the row.
    # Editing the committed golden itself is refused with exit 3 by design;
    # `GoldenValidationTest` covers that direction.

    def run_context_mutation(self, name: str, apply) -> tuple[int, str]:
        return run_main(
            GOLDEN,
            self.surfaces,
            {"stage": "context", "name": name, "apply": apply},
        )

    def test_context_history_note_change_is_named(self) -> None:
        def mutate(queries):
            payload, state = context_state(queries, self.surfaces.qid, 0)
            state["history_note"] = state["history_note"] + " "
            write_state(payload, state)

        code, output = self.run_context_mutation("history", mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE judge.payload.state", output)
        self.assertIn("history:", output)

    def test_context_merge_order_is_named(self) -> None:
        def mutate(queries):
            payload, state = context_state(queries, self.surfaces.qid, 1)
            state["previously_retrieved_evidence"].reverse()
            write_state(payload, state)

        code, output = self.run_context_mutation("merge", mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE judge.payload.state", output)
        self.assertIn("merge:", output)

    def test_context_merge_value_from_context_is_named(self) -> None:
        merge = next(
            cell
            for cell in self.surfaces.context_stage["cells"]
            if cell["name"] == "merge"
        )
        context_titles = {
            entry["id"]: entry["title"] for entry in merge["context"]["evidence"]
        }

        def mutate(queries):
            payload, state = context_state(queries, self.surfaces.qid, 1)
            for entry in state["previously_retrieved_evidence"]:
                if entry["passage_id"] in context_titles:
                    entry["title"] = context_titles[entry["passage_id"]]
            write_state(payload, state)

        code, output = self.run_context_mutation("merge", mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE judge.payload.state", output)

    def test_context_empty_history_previous_score_is_named(self) -> None:
        def mutate(queries):
            record = queries[self.surfaces.qid]
            payload, state = context_state(queries, self.surfaces.qid, len(record["payloads"]) - 1)
            for entry in state["previously_retrieved_evidence"]:
                entry.pop("previous_jev_score", None)
            write_state(payload, state)

        code, output = self.run_context_mutation("empty-history-score", mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE judge.payload.state", output)

    def test_context_original_question_fallback_is_named(self) -> None:
        def mutate(queries):
            record = queries[self.surfaces.qid]
            payload, state = context_state(queries, self.surfaces.qid, 0)
            state["original_question"] = record["query"]
            write_state(payload, state)

        code, output = self.run_context_mutation("empty-history", mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE judge.payload.state", output)

    def test_context_heading_always_present_is_named(self) -> None:
        name, hop = mixed_heading_cell(self.surfaces)

        def mutate(queries):
            payload = queries[self.surfaces.qid]["payloads"][hop]
            payload["heading"] = [True] * len(payload["heading"])

        code, output = self.run_context_mutation(name, mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE judge.payload.heading", output)

    def test_context_heading_always_absent_is_named(self) -> None:
        name, hop = mixed_heading_cell(self.surfaces)

        def mutate(queries):
            payload = queries[self.surfaces.qid]["payloads"][hop]
            payload["heading"] = [False] * len(payload["heading"])

        code, output = self.run_context_mutation(name, mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE judge.payload.heading", output)

    def test_context_previous_decisions_normalisation_is_named(self) -> None:
        def mutate(queries):
            payload, state = context_state(queries, self.surfaces.qid, 0)
            state["previous_decisions"] = [
                {key: decision[key] for key in sorted(decision)}
                for decision in state["previous_decisions"]
            ]
            write_state(payload, state)

        code, output = self.run_context_mutation("history", mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE judge.payload.state", output)

    def test_context_trailing_state_character_is_named(self) -> None:
        def mutate(queries):
            payload = queries[self.surfaces.qid]["payloads"][0]
            payload["state"] = payload["state"] + " "
            payload["state_sha256"] = hashlib.sha256(
                payload["state"].encode("utf-8")
            ).hexdigest()

        code, output = self.run_context_mutation("unicode", mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE judge.payload.state", output)
        self.assertIn("DIVERGENCE judge.payload.state_sha256", output)

    def test_a_drifted_turn_one_names_the_chain_row(self) -> None:
        # A reversed turn-1 candidate order is a real turn-1 drift: the chain's
        # derived context then differs from the committed one, and the checker
        # must name `context.chain` instead of aborting on an unorderable row.
        def mutate(queries):
            record = queries[self.surfaces.qid]
            record["candidates"].reverse()

        code, output = self.run_context_mutation("none", mutate)
        self.assertEqual(1, code, output)
        self.assertIn("DIVERGENCE context.chain", output)
        self.assertNotIn("HARNESS:", output)

    def test_the_golden_pins_the_unicode_separator_state(self) -> None:
        # The state carries U+0085/U+2028/U+2029 literally (`compact_json`
        # leaves them), so a live `ci_check` run exercises the row reader on
        # them: the state row must stay one row.
        cell = next(
            cell
            for cell in self.surfaces.context_stage["cells"]
            if cell["name"] == "context-shapes"
        )
        state = cell["queries"][self.surfaces.qid]["payloads"][0]["state"]
        for character in ("\u0085", "\u2028", "\u2029"):
            self.assertIn(character, state)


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

    # -- the multi-turn context stage ---------------------------------------

    def edit_context(self, golden: Path, edit) -> None:
        path = golden / "reference" / "context.json"
        document = json.loads(path.read_text(encoding="utf-8"))
        edit(document)
        path.write_text(
            json.dumps(document, ensure_ascii=False, separators=(",", ":")),
            encoding="utf-8",
        )

    def test_context_file_is_required(self) -> None:
        golden = self.copy_golden()
        (golden / "reference" / "context.json").unlink()
        code, output = self.run_golden(golden)
        self.assert_refused(code, output, "reference/context.json")

    def test_a_dropped_context_cell_exits_three(self) -> None:
        code, output = self.mutate(
            lambda m, g: self.edit_context(g, lambda document: document["cells"].pop()),
            rehash=True,
        )
        self.assert_refused(code, output, "records cells")

    def test_altered_context_state_hash_exits_three(self) -> None:
        def edit(document):
            record = document["cells"][1]["queries"][document["qid"]]
            record["payloads"][0]["state_sha256"] = "0" * 64

        code, output = self.mutate(
            lambda m, g: self.edit_context(g, edit), rehash=True
        )
        self.assert_refused(code, output, "state_sha256")

    def test_altered_context_max_hops_exits_three(self) -> None:
        def edit(document):
            document["cells"][1]["max_hops"] += 1

        code, output = self.mutate(
            lambda m, g: self.edit_context(g, edit), rehash=True
        )
        self.assert_refused(code, output, "runs at max_hops")

    def test_dropped_context_selector_exits_three(self) -> None:
        code, output = self.mutate(
            lambda m, g: m["selectors"].pop("context"), resync_digest=True
        )
        self.assert_refused(code, output, "selectors.context")

    def test_altered_context_selector_cell_exits_three(self) -> None:
        def edit(manifest, golden):
            # `merge` runs at hop 1; asking for 2 is a real alteration.
            manifest["selectors"]["context"]["cells"][3]["max_hops"] = 2

        code, output = self.mutate(edit, resync_digest=True)
        self.assert_refused(code, output, "selectors.context")

    def test_a_context_cell_losing_its_previous_score_exits_three(self) -> None:
        def edit(document):
            cell = next(
                cell
                for cell in document["cells"]
                if cell["name"] == "empty-history-score"
            )
            record = cell["queries"][document["qid"]]
            payload = record["payloads"][-1]
            state = json.loads(payload["state"])
            for entry in state["previously_retrieved_evidence"]:
                entry.pop("previous_jev_score", None)
            payload["state"] = json.dumps(
                state, ensure_ascii=False, separators=(",", ":")
            )
            payload["state_sha256"] = hashlib.sha256(
                payload["state"].encode("utf-8")
            ).hexdigest()

        code, output = self.mutate(
            lambda m, g: self.edit_context(g, edit), rehash=True
        )
        self.assert_refused(code, output, "no longer exercises its branches")

    def test_a_context_cell_losing_its_shape_exits_three(self) -> None:
        def drop_duplicate(document):
            cell = next(
                cell
                for cell in document["cells"]
                if cell["name"] == "context-shapes"
            )
            cell["context"]["evidence"].pop()

        code, output = self.mutate(
            lambda m, g: self.edit_context(g, drop_duplicate), rehash=True
        )
        self.assert_refused(code, output, "duplicate context id")

    def test_a_context_cell_dropping_below_candidate_k_exits_three(self) -> None:
        def shrink(document):
            cell = next(
                cell
                for cell in document["cells"]
                if cell["name"] == "context-shapes"
            )
            entries = cell["context"]["evidence"]
            # The duplicate pair, the scored entry and the empty heading stay;
            # the unique id count drops to three, below `candidate_k` 7.
            cell["context"]["evidence"] = entries[:3] + [entries[-1]]

        code, output = self.mutate(
            lambda m, g: self.edit_context(g, shrink), rehash=True
        )
        self.assert_refused(code, output, "more than candidate_k")

    def test_the_context_free_cell_may_not_record_payloads(self) -> None:
        def edit(document):
            cell = next(
                cell for cell in document["cells"] if cell["name"] == "none"
            )
            record = cell["queries"][document["qid"]]
            payload = {
                "state": "{}",
                "state_sha256": hashlib.sha256(b"{}").hexdigest(),
                "questions": '{"candidate_1":{"type":"noul"}}',
                "heading": [False],
                "batches": [1],
            }
            # One payload per judge round keeps the length check quiet, so the
            # context-free-cell guard is the assertion under test.
            record["payloads"] = [dict(payload) for _ in record["pool_ids"]]

        code, output = self.mutate(
            lambda m, g: self.edit_context(g, edit), rehash=True
        )
        self.assert_refused(
            code, output, "has no context but recorded payloads"
        )

    def test_an_over_budget_golden_exits_three(self) -> None:
        golden = self.copy_golden()
        path = golden / "reference" / "query.json"
        path.write_bytes(path.read_bytes() + b" " * ci_check.SIZE_LIMIT)
        self.rehash(golden)
        code, output = self.run_golden(golden)
        self.assert_refused(code, output, "byte budget")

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


class FileDigestBackportTest(unittest.TestCase):
    """`reference.file_digest`, the harness's backport of `hashlib.file_digest`
    (3.11+): it hashes a binary file as `hashlib.sha256` does, for a name and
    for a callable, at every size around a `2**18`-byte chunk boundary; a
    `BytesIO` from its buffer; refuses what is not open for binary reading;
    and it is installed only where the interpreter lacks the function.  On
    3.11+ every case is also run through the stdlib's own function."""

    SIZES = (0, 1, 2**18 - 1, 2**18, 2**18 + 1, 3 * 2**18 + 7)

    def test_a_binary_file_hashes_as_sha256_of_its_whole_content(self) -> None:
        pattern = bytes(range(256))
        # A real file, not a `BytesIO`: it has no `getbuffer`, so the chunked
        # `readinto` loop is the code that runs.
        with tempfile.TemporaryFile() as stream:
            for size in self.SIZES:
                content = (pattern * (size // len(pattern) + 1))[:size]
                expected = hashlib.sha256(content).digest()
                for digest in ("sha256", hashlib.sha256):
                    with self.subTest(size=size, digest=digest):
                        stream.seek(0)
                        stream.truncate()
                        stream.write(content)
                        stream.seek(0)
                        result = reference.file_digest(stream, digest)
                        self.assertEqual((result.name, result.digest()), ("sha256", expected))
                        if hasattr(hashlib, "file_digest"):
                            stream.seek(0)
                            native = hashlib.file_digest(stream, digest)
                            self.assertEqual(result.digest(), native.digest())

    def test_a_bytesio_is_hashed_from_its_buffer_whatever_its_position(self) -> None:
        # The zero-copy branch: the whole buffer is hashed from wherever the
        # position is, and the position stays there - nothing is read.
        pattern = bytes(range(256))
        for size in self.SIZES:
            content = (pattern * (size // len(pattern) + 1))[:size]
            expected = hashlib.sha256(content).digest()
            for position in sorted({0, size // 2, size}):
                with self.subTest(size=size, position=position):
                    stream = io.BytesIO(content)
                    stream.seek(position)
                    result = reference.file_digest(stream, "sha256")
                    self.assertEqual(result.digest(), expected)
                    self.assertEqual(stream.tell(), position)
                    if hasattr(hashlib, "file_digest"):
                        native_stream = io.BytesIO(content)
                        native_stream.seek(position)
                        native = hashlib.file_digest(native_stream, "sha256")
                        self.assertEqual(
                            (result.digest(), stream.tell()),
                            (native.digest(), native_stream.tell()),
                        )

    def test_what_is_not_open_for_binary_reading_raises_value_error(self) -> None:
        # The `readable()` guard.  `ValueError` is the type the stdlib raises
        # (`Lib/hashlib.py:224-226`, this host's `/usr/lib/python3.12/hashlib.py`
        # of CPython 3.12.3) for a file open only for writing (not readable)
        # and for a text-mode object (no `readinto`); nothing is read.
        streams = {
            "write-only file": lambda: tempfile.TemporaryFile(mode="wb"),
            "text file": lambda: tempfile.TemporaryFile(mode="w+"),
            "StringIO": lambda: io.StringIO("text"),
        }
        for label, open_stream in streams.items():
            with self.subTest(stream=label), open_stream() as stream:
                with self.assertRaises(ValueError) as raised:
                    reference.file_digest(stream, "sha256")
                self.assertIs(type(raised.exception), ValueError)
                if hasattr(hashlib, "file_digest"):
                    with self.assertRaises(ValueError) as native:
                        hashlib.file_digest(stream, "sha256")
                    self.assertIs(type(native.exception), type(raised.exception))

    def test_the_backport_is_installed_only_where_the_interpreter_lacks_it(self) -> None:
        def set_to(value: object) -> None:
            """Make `hashlib.file_digest` `value`, or absent when it is `None`."""
            if value is None:
                if hasattr(hashlib, "file_digest"):
                    del hashlib.file_digest
            else:
                hashlib.file_digest = value

        before = getattr(hashlib, "file_digest", None)
        try:
            # Once from each prior state, so the backport is exercised from
            # "absent" and from "present" on any interpreter: 3.10 starts
            # without the function, 3.11+ with the stdlib's.
            for state, prior in (("absent", None), ("present", object())):
                with self.subTest(prior=state):
                    set_to(prior)
                    # From the state it was left in: installed only where it
                    # was lacking, and what was there stays otherwise.
                    self.assertIs(reference.backport_file_digest(), prior is None)
                    self.assertIs(
                        getattr(hashlib, "file_digest", None),
                        reference.file_digest if prior is None else prior,
                    )
                    # Gone since: the install happens whatever was there before.
                    set_to(None)
                    self.assertTrue(reference.backport_file_digest())
                    self.assertIs(hashlib.file_digest, reference.file_digest)
                    sentinel = object()
                    hashlib.file_digest = sentinel
                    self.assertFalse(reference.backport_file_digest())
                    self.assertIs(hashlib.file_digest, sentinel)
                    # Whatever was there before is back: not always "absent".
                    set_to(prior)
                    self.assertIs(getattr(hashlib, "file_digest", None), prior)
        finally:
            set_to(before)


class DirectoryCorpusDivergenceTest(unittest.TestCase):
    """`directory_corpus.divergences`, the differential's comparison of the
    bench loader's `source_files` rows with the reference's: a row listed on
    one side only is named once, with its side and the row."""

    ROWS = [(1, "a01__one.txt", "d1"), (2, "a02__two.txt", "d2"), (3, "a03__three.txt", "d3")]

    def test_a_row_on_one_side_only_is_named_with_its_side(self) -> None:
        # Equal fingerprints: the one-sided row is the only difference.
        formula = "0" * 64
        # The port's last row gone: a row on the reference side only.
        self.assertEqual(
            directory_corpus.divergences(self.ROWS, self.ROWS[:-1], formula, formula),
            ["source_files: a row on the reference side only: (3, 'a03__three.txt', 'd3')"],
        )
        # One row more on the port's side: named as the port's.
        self.assertEqual(
            directory_corpus.divergences(self.ROWS[:-1], self.ROWS, formula, formula),
            ["source_files: a row on the port side only: (3, 'a03__three.txt', 'd3')"],
        )
        self.assertEqual(directory_corpus.divergences(self.ROWS, self.ROWS, formula, formula), [])


SOURCE_GOLDEN = HERE / "golden-source"


class SourceGolden:
    """The committed `golden-source/`, copied so a test can mutate it."""

    def __init__(self) -> None:
        self.directory = Path(tempfile.mkdtemp(prefix="sag2-source-golden-test-"))
        self.root = self.directory / "golden-source"
        shutil.copytree(SOURCE_GOLDEN, self.root)

    def cleanup(self) -> None:
        shutil.rmtree(self.directory, ignore_errors=True)

    def manifest(self) -> dict:
        return json.loads((self.root / "manifest.json").read_text(encoding="utf-8"))

    def write_manifest(self, value: dict) -> None:
        (self.root / "manifest.json").write_text(
            json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )

    def refresh_file_entry(self, name: str) -> None:
        manifest = self.manifest()
        data = (self.root / name).read_bytes()
        for entry in manifest["files"]:
            if entry["path"] == name:
                entry["bytes"] = len(data)
                entry["sha256"] = hashlib.sha256(data).hexdigest()
                break
        else:
            raise AssertionError(f"{name} is not listed")
        self.write_manifest(manifest)


def run_source(golden: SourceGolden, surfaces=None) -> tuple[int, str]:
    """Run `ci_check --source-golden`; with `surfaces`, fake the port side.

    `surfaces` is `(build, read, probe_surfaces)`: the build/read surfaces and a
    mapping from probe name to the read surface its mutated index produces.
    """
    output = io.StringIO()
    arguments = [
        "--source-golden",
        "--source-golden-dir",
        str(golden.root),
        "--bench",
        sys.executable,
    ]
    with redirect_stdout(output), redirect_stderr(output), ExitStack() as stack:
        if surfaces is not None:
            build, read, probe_surfaces = surfaces
            stack.enter_context(
                mock.patch.object(
                    ci_check, "source_build_index", return_value=Path("port-out/index.sqlite")
                )
            )
            stack.enter_context(
                mock.patch.object(ci_check, "source_build_rows", return_value=copy.deepcopy(build))
            )

            def read_surface(bench, index, queries, tree, texts):
                name = Path(str(index)).parent.name
                if name in probe_surfaces:
                    return copy.deepcopy(probe_surfaces[name])
                return copy.deepcopy(read)

            stack.enter_context(
                mock.patch.object(ci_check, "source_read_surface", side_effect=read_surface)
            )
            stack.enter_context(
                mock.patch.object(
                    ci_check,
                    "source_copy_fixture",
                    side_effect=lambda index, tree, target: (
                        target / "index.sqlite",
                        target,
                    ),
                )
            )
            stack.enter_context(
                mock.patch.object(
                    ci_check,
                    "source_apply_probe",
                    return_value={"document_id": 1, "chunk_id": None},
                )
            )
        code = ci_check.main(arguments)
    return code, output.getvalue()


class SourceGoldenValidationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.golden = SourceGolden()

    def tearDown(self) -> None:
        self.golden.cleanup()

    def assert_rejected(self, needle: str) -> None:
        code, output = run_source(self.golden)
        self.assertEqual(ci_check.EXIT_GOLDEN, code, output)
        self.assertIn(needle, output)

    def test_the_committed_tree_loads(self) -> None:
        data = ci_check.load_source_golden(self.golden.root)
        self.assertEqual(
            tuple(qid for qid, _ in data["queries"]),
            ci_check.EXPECTED_SOURCE_QIDS,
        )
        self.assertEqual(len(data["build"]["chunks"]), 10)
        self.assertEqual(len(data["build"]["source_files"]), 9)

    def test_the_committed_tree_discriminates_a_contiguous_slicer(self) -> None:
        data = ci_check.load_source_golden(self.golden.root)
        self.assertEqual(
            ci_check.join_discriminating_rows(data),
            [10],
            "the multispan chunk's gap is not \"\\n\\n\", so its body is not the "
            "contiguous start..end slice",
        )

    def test_a_golden_without_a_gap_row_is_not_discriminating(self) -> None:
        data = ci_check.load_source_golden(self.golden.root)
        for chunk in data["build"]["chunks"]:
            spans = (
                json.loads(chunk["spans"])
                if isinstance(chunk["spans"], str)
                else chunk["spans"]
            )
            if len(spans) > 1:
                chunk["spans"] = json.dumps([[spans[0][0], spans[-1][1]]])
        self.assertEqual(ci_check.join_discriminating_rows(data), [])

    def test_a_dropped_selector_is_exit_three(self) -> None:
        manifest = self.golden.manifest()
        del manifest["selectors"]["probes"]
        self.golden.write_manifest(manifest)
        self.assert_rejected("selectors.probes is missing")

    def test_an_altered_selector_is_exit_three(self) -> None:
        manifest = self.golden.manifest()
        manifest["selectors"]["limit"] = 1
        manifest["selectors_sha256"] = ci_check.selectors_digest(manifest["selectors"])
        self.golden.write_manifest(manifest)
        self.assert_rejected("selectors.limit")

    def test_a_stale_selector_digest_is_exit_three(self) -> None:
        manifest = self.golden.manifest()
        manifest["selectors_sha256"] = "0" * 64
        self.golden.write_manifest(manifest)
        self.assert_rejected("selectors_sha256 does not match")

    def test_an_altered_file_is_exit_three(self) -> None:
        path = self.golden.root / "queries.tsv"
        data = bytearray(path.read_bytes())
        data[0] = ord("Q") if data[0] != ord("Q") else ord("q")
        path.write_bytes(bytes(data))
        self.assert_rejected("has sha256")

    def test_an_unlisted_file_is_exit_three(self) -> None:
        (self.golden.root / "stale.txt").write_text("stale", encoding="utf-8")
        self.assert_rejected("the manifest does not list")

    def test_a_missing_file_is_exit_three(self) -> None:
        (self.golden.root / "sources" / "astral.md").unlink()
        self.assert_rejected("is missing the item")

    def test_a_reordered_query_set_is_exit_three(self) -> None:
        path = self.golden.root / "queries.tsv"
        lines = path.read_text(encoding="utf-8").splitlines()
        path.write_text("\n".join(reversed(lines)) + "\n", encoding="utf-8")
        self.golden.refresh_file_entry("queries.tsv")
        self.assert_rejected("queries.tsv holds")

    def test_a_changed_probe_list_is_exit_three(self) -> None:
        manifest = self.golden.manifest()
        manifest["probes"][0]["port"] = "source_io"
        manifest["selectors_sha256"] = ci_check.selectors_digest(manifest["selectors"])
        self.golden.write_manifest(manifest)
        self.assert_rejected("probes are")

    def test_a_changed_python_pin_is_exit_three(self) -> None:
        manifest = self.golden.manifest()
        manifest["environment"]["python"] = "3.99.0"
        self.golden.write_manifest(manifest)
        self.assert_rejected("this checker pins")

    def test_a_source_digest_mismatch_is_exit_three(self) -> None:
        corpus = (self.golden.root / "corpus.jsonl").read_text(encoding="utf-8")
        altered = corpus.replace('"sha256":"', '"sha256":"0', 1)
        (self.golden.root / "corpus.jsonl").write_text(altered, encoding="utf-8")
        manifest = self.golden.manifest()
        data = (self.golden.root / "corpus.jsonl").read_bytes()
        manifest["corpus_fingerprint"] = hashlib.sha256(data).hexdigest()
        manifest["corpus_bytes"] = len(data)
        for entry in manifest["files"]:
            if entry["path"] == "corpus.jsonl":
                entry["bytes"] = len(data)
                entry["sha256"] = hashlib.sha256(data).hexdigest()
        self.golden.write_manifest(manifest)
        self.assert_rejected("does not match the committed source file")


class SourceGoldenDivergenceTest(unittest.TestCase):
    def setUp(self) -> None:
        self.golden = SourceGolden()
        data = ci_check.load_source_golden(self.golden.root)
        self.build = data["build"]
        self.read = data["read"]
        self.probe_surfaces = {
            name: {
                qid: {
                    "query": record["query"],
                    "expression": record["expression"],
                    "hop0": [],
                    "chunks": [],
                    "error": class_,
                }
                for qid, record in self.read.items()
            }
            for name, class_, _reference in ci_check.EXPECTED_SOURCE_PROBES
        }

    def tearDown(self) -> None:
        self.golden.cleanup()

    def run_surfaces(self, build=None, read=None, probes=None) -> tuple[int, str]:
        return run_source(
            self.golden,
            surfaces=(
                self.build if build is None else build,
                self.read if read is None else read,
                self.probe_surfaces if probes is None else probes,
            ),
        )

    def test_identical_surfaces_exit_zero(self) -> None:
        code, output = self.run_surfaces()
        self.assertEqual(ci_check.EXIT_OK, code, output)
        self.assertIn("differential-source-golden: OK", output)

    def test_a_swapped_chunk_is_named(self) -> None:
        build = copy.deepcopy(self.build)
        build["chunks"][0], build["chunks"][1] = build["chunks"][1], build["chunks"][0]
        code, output = self.run_surfaces(build=build)
        self.assertEqual(ci_check.EXIT_DIVERGENCE, code, output)
        self.assertIn("DIVERGENCE build.build.chunks[0]", output)

    def test_a_contiguous_slice_body_is_named(self) -> None:
        # A reader that ignored `spans` and served `text[start_char:end_char]`
        # must fail: the multispan chunk's gap is a repeated heading, not
        # `"\n\n"`, so its committed body is the span join only.
        data = ci_check.load_source_golden(self.golden.root)
        chunk_id = ci_check.join_discriminating_rows(data)[0]
        chunk = next(
            entry for entry in data["build"]["chunks"] if entry["id"] == chunk_id
        )
        spans = (
            json.loads(chunk["spans"])
            if isinstance(chunk["spans"], str)
            else chunk["spans"]
        )
        path = next(
            row["path"]
            for row in data["build"]["source_files"]
            if row["document_id"] == chunk["document_id"]
        )
        text = data["sources"][path].decode("utf-8")
        contiguous = text[spans[0][0] : spans[-1][1]]
        read = copy.deepcopy(self.read)
        changed = 0
        for record in read.values():
            for served in record["chunks"]:
                if served["id"] == chunk_id:
                    served["content_sha256"] = hashlib.sha256(
                        contiguous.encode("utf-8")
                    ).hexdigest()
                    changed += 1
        self.assertGreater(changed, 0)
        code, output = self.run_surfaces(read=read)
        self.assertEqual(ci_check.EXIT_DIVERGENCE, code, output)
        self.assertIn("content_sha256", output)

    def test_a_golden_without_a_discriminating_row_is_exit_three(self) -> None:
        with mock.patch.object(ci_check, "join_discriminating_rows", return_value=[]):
            code, output = self.run_surfaces()
        self.assertEqual(ci_check.EXIT_GOLDEN, code, output)
        self.assertIn("no multi-span chunk whose gap is", output)

    def test_a_one_ulp_score_is_named(self) -> None:
        read = copy.deepcopy(self.read)
        record = next(record for record in read.values() if record["hop0"])
        bits = int(record["hop0"][0]["score"], 16)
        record["hop0"][0]["score"] = f"{bits + 1:016x}"
        code, output = self.run_surfaces(read=read)
        self.assertEqual(ci_check.EXIT_DIVERGENCE, code, output)
        self.assertIn("DIVERGENCE read.", output)
        self.assertIn(".score", output)

    def test_a_missing_probe_error_is_named(self) -> None:
        probes = copy.deepcopy(self.probe_surfaces)
        for record in probes["byte_change"].values():
            record["error"] = None
        code, output = self.run_surfaces(probes=probes)
        self.assertEqual(ci_check.EXIT_DIVERGENCE, code, output)
        self.assertIn("DIVERGENCE probe.byte_change.port", output)

    def test_a_served_mutated_chunk_is_named(self) -> None:
        probes = copy.deepcopy(self.probe_surfaces)
        probes["byte_change"]["q0"]["chunks"] = [
            copy.deepcopy(self.read["q0"]["chunks"][0])
        ]
        code, output = self.run_surfaces(probes=probes)
        self.assertEqual(ci_check.EXIT_DIVERGENCE, code, output)
        self.assertIn("DIVERGENCE probe.byte_change.served", output)


DUMP_HEADER = (
    "# sag2-bench dump\n"
    "# limit 5\n"
    "# max_hops 0\n"
    "# seed_k 3\n"
    "# expansion_term_limit 20\n"
)


class DumpModeHeaderTest(unittest.TestCase):
    """The dump's `# source_dir` header binds the replay's mode."""

    def test_a_materialised_replay_refuses_a_contentless_dump(self) -> None:
        with self.assertRaises(ci_check.query_port.PortError):
            ci_check.query_port.parse(DUMP_HEADER + "# source_dir /tmp/tree\n")

    def test_a_contentless_replay_requires_the_header(self) -> None:
        with self.assertRaises(ci_check.query_port.PortError):
            ci_check.query_port.parse(DUMP_HEADER, expect_source_dir=True)

    def test_an_agreeing_mode_parses(self) -> None:
        materialised = ci_check.query_port.parse(DUMP_HEADER)
        self.assertEqual(materialised["meta"]["limit"], "5")
        contentless = ci_check.query_port.parse(
            DUMP_HEADER + "# source_dir /tmp/tree\n", expect_source_dir=True
        )
        self.assertEqual(contentless["queries"], {})

    def test_the_source_parser_rejects_the_other_mode(self) -> None:
        with self.assertRaises(ci_check.source_dir.HarnessFailure):
            ci_check.source_dir.parse_dump(DUMP_HEADER, require_source_dir=True)
        with self.assertRaises(ci_check.source_dir.HarnessFailure):
            ci_check.source_dir.parse_dump(
                DUMP_HEADER + "# source_dir /tmp/tree\n", require_source_dir=False
            )


if __name__ == "__main__":
    unittest.main()
