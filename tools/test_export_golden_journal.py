#!/usr/bin/env python3
"""Tests for the journal code of `tools/export_golden.py`, Gate C's committed journal.

Run from the repository root with

    python3.12 -m unittest discover -s tools -p 'test_*.py' -v

The exporter's interpreter gate (the `sys.version_info` check that opens
`export_golden.py`) is CPython >= 3.12, so this
file is skipped below it.  Standard library only: neither the reference checkout nor
`aiohttp` is imported - the exporter takes `sag2` inside `main()` and the oracle is
stood in by a fixed answer - and the exporter's one import that is not standard
library, `regex` (it compiles `CATEGORY_PATTERNS` while it loads), is stood in for
the import by a module whose `compile` returns the pattern; the journal code touches
neither.

What is pinned, against the committed `golden/search.jsonl.gz` and
`golden/journal/jev/`:

* `_payload_digest`: every digest the golden recorded for a payload is the digest
  of that payload under its case's endpoint, and every committed record file is
  named by the digest of the request it holds;
* `journal_records`: a record is `endpoint`, `request`, `raw_response`, `response`
  in that order, two-space indented with one final newline, `response` the parse
  of `raw_response`; one record per distinct payload, the committed files' names
  exactly; a recorded digest that differs from its payload's is refused;
* `write_journal`: a record file that is not among the records is removed, the set
  afterwards is exactly the records, and the provenance note is written beside
  `jev/`;
* `committed_search_cases`: the committed file's cases, in file order.
"""

from __future__ import annotations

import copy
import gzip
import json
import os
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

if sys.version_info < (3, 12):  # the exporter's own interpreter gate
    raise unittest.SkipTest("export_golden.py requires CPython >= 3.12")

TOOLS = Path(__file__).resolve().parent
GOLDEN = TOOLS.parent / "golden"
JOURNAL = GOLDEN / "journal"
RECORDS = JOURNAL / "jev"
KEYS = ["endpoint", "request", "raw_response", "response"]

# The exporter re-execs the interpreter unless the hash seed is fixed.
os.environ["PYTHONHASHSEED"] = "0"
try:
    import regex  # noqa: F401
except ImportError:
    stood_in = types.ModuleType("regex")
    stood_in.compile = lambda pattern: pattern
    sys.modules["regex"] = stood_in
sys.path.insert(0, str(TOOLS))
import export_golden  # noqa: E402

FIXED_ANSWER = {
    "model": "fixed",
    "answers": {"q": {"type": "noul", "noul": 0.5}},
    "usage": {"input_tokens": 1, "output_tokens": 1},
    "request_attempts": 1,
}


class FixedOracle:
    """The oracle stood in: every payload gets `FIXED_ANSWER`."""

    async def request(self, payload):
        return FIXED_ANSWER


def compact(value) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def one_final_newline(text: str) -> bool:
    return text.endswith("\n") and not text.endswith("\n\n")


class JournalTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.cases = export_golden.committed_search_cases(GOLDEN)
        cls.committed = {
            path.stem: path.read_text(encoding="utf-8") for path in RECORDS.glob("*.json")
        }

    def payloads(self):
        """`(endpoint, payload, recorded digest)` of every recorded payload, in file order."""
        for case in self.cases:
            for text, recorded in zip(case["payloads"], case["payloads_sha256"]):
                yield case["endpoint"], json.loads(text), recorded

    def records(self, cases):
        """`journal_records` over `cases`, the oracle stood in."""
        with mock.patch.object(export_golden, "oracle_jev", lambda sag2: FixedOracle()):
            return export_golden.journal_records(cases, None)

    def test_committed_search_cases_are_the_file_s_cases_in_file_order(self) -> None:
        with gzip.open(GOLDEN / "search.jsonl.gz", "rt", encoding="utf-8") as stream:
            lines = [json.loads(line) for line in stream]
        self.assertEqual(self.cases, lines)

    def test_every_recorded_digest_is_the_digest_of_its_payload_under_its_endpoint(self) -> None:
        seen = set()
        for endpoint, payload, recorded in self.payloads():
            with self.subTest(digest=recorded):
                self.assertEqual(export_golden._payload_digest(payload, endpoint), recorded)
                seen.add(recorded)
        # One committed record per distinct payload, and no other.
        self.assertEqual(seen, set(self.committed))

    def test_a_record_is_the_reference_s_shape_with_one_final_newline(self) -> None:
        records = self.records(self.cases)
        self.assertEqual(set(records), set(self.committed))
        requests = {(endpoint, compact(payload)) for endpoint, payload, _ in self.payloads()}
        for digest, text in records.items():
            with self.subTest(digest=digest):
                self.assertTrue(one_final_newline(text), "one final newline")
                record = json.loads(text)
                self.assertEqual(list(record), KEYS)
                self.assertIn((record["endpoint"], compact(record["request"])), requests)
                self.assertEqual(
                    export_golden._payload_digest(record["request"], record["endpoint"]), digest
                )
                self.assertEqual(record["raw_response"], compact(FIXED_ANSWER))
                self.assertEqual(record["response"], FIXED_ANSWER)
                self.assertEqual(text, json.dumps(record, ensure_ascii=False, indent=2) + "\n")

    def test_a_recorded_digest_that_differs_from_its_payload_is_refused(self) -> None:
        case = copy.deepcopy(self.cases[0])
        case["payloads_sha256"] = ["0" * 64] + list(case["payloads_sha256"][1:])
        with self.assertRaises(SystemExit) as raised:
            self.records([case])
        self.assertIn(case["case_id"], str(raised.exception))
        self.assertIn("0" * 64, str(raised.exception))

    def test_write_journal_removes_a_stale_record_and_keeps_the_set_exactly(self) -> None:
        records = {"a" * 64: "a record\n", "b" * 64: "another record\n"}
        names = sorted(f"{digest}.json" for digest in records)
        with tempfile.TemporaryDirectory() as temporary:
            out = Path(temporary)
            jev = out / "journal" / "jev"
            jev.mkdir(parents=True)
            (jev / f"{'c' * 64}.json").write_text("a stale record\n", encoding="utf-8")
            (jev / f"{'a' * 64}.attempt-0001.json").write_text("an attempt\n", encoding="utf-8")
            self.assertEqual(export_golden.write_journal(records, out), (2, 2))
            self.assertEqual(sorted(path.name for path in jev.iterdir()), names)
            self.assertEqual((jev / f"{'a' * 64}.json").read_text(encoding="utf-8"), "a record\n")
            # The provenance note is the exporter's text, beside `jev/`, never inside it.
            note = out / "journal" / "README.md"
            self.assertEqual(note.read_text(encoding="utf-8"), export_golden.JOURNAL_README)
            self.assertIn(f"generator {export_golden.GENERATOR_VERSION}", note.read_text(encoding="utf-8"))
            # The same records again: nothing to remove, the set unchanged.
            self.assertEqual(export_golden.write_journal(records, out), (2, 0))
            self.assertEqual(sorted(path.name for path in jev.iterdir()), names)

    def test_every_committed_record_is_keyed_and_shaped_as_the_reference_writes_it(self) -> None:
        self.assertTrue(self.committed)
        for digest, text in self.committed.items():
            with self.subTest(digest=digest):
                self.assertTrue(one_final_newline(text), "one final newline")
                record = json.loads(text)
                self.assertEqual(list(record), KEYS)
                self.assertEqual(
                    export_golden._payload_digest(record["request"], record["endpoint"]), digest
                )
                self.assertEqual(record["response"], json.loads(record["raw_response"]))
                self.assertEqual(text, json.dumps(record, ensure_ascii=False, indent=2) + "\n")

    def test_the_committed_provenance_note_is_what_the_exporter_writes(self) -> None:
        self.assertEqual(
            (JOURNAL / "README.md").read_text(encoding="utf-8"), export_golden.JOURNAL_README
        )


if __name__ == "__main__":
    unittest.main()
