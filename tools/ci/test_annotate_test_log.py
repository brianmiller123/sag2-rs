#!/usr/bin/env python3
"""Tests for `tools/ci/annotate_test_log.py`, the `test` job's annotations.

Run with `python3 tools/ci/test_annotate_test_log.py`.

Every test drives the real script: it writes a capture to a temporary file and
runs `annotate_test_log.main` on it, so a test fails if the annotator stops
reporting what a failed or cancelled `test` job needs on its check.  The
captures have the shape `cargo test` printed with Rust 1.100.0 — one binary
with a passing, a failing and an ignored test, unless a test says otherwise.
No build is needed.

Coverage:

* a failing test: its section label, name, panic site and message appear, and a
  passed test's name does not;
* a rustc error in the prelude, with the lines after it;
* a test that never finished: by name, as the last line without a newline, and
  the one the default harness leaves no line for;
* a process-death line, and the death words in a test's or a crate's name;
* a `Running` line with Windows separators and a `.exe`, in a capture with CRLF;
* ANSI-coloured `Running` and `error` lines;
* more failures than the limits carry: every message within its bound, at most
  ten of each kind, the count of the rest stated, the first failure still there;
* a passing log annotates nothing; a missing argument and a missing file exit 2;
* what a failing test captured is not cargo's own output; the escapes of a
  message, its three lines and 300 characters, the cut of a long entry, an
  undecodable byte and a stdout that is not UTF-8.
"""

from __future__ import annotations

import io
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import annotate_test_log  # noqa: E402  - local module after the path insert

SCRIPT = HERE / "annotate_test_log.py"

# cargo's own lines, as `CARGO_TERM_COLOR=always` colours them.
GREEN, RED, RESET = "\x1b[1m\x1b[92m", "\x1b[1m\x1b[91m", "\x1b[0m"
HASH = "5f12ba2a02449627"
LIB = f"target/debug/build/sag2_json/{HASH}/out/sag2_json-{HASH}"
CORE = f"target/debug/build/sag2_core/{HASH}/out/sag2_core-{HASH}"
RUNNING = f"     Running unittests src/lib.rs ({LIB})"

CARGO_ERROR = "::error::error: test failed, to rerun pass `--lib`"
FAILING_TEST = (
    "::error::sag2_json: tests::reports_a_mismatched_sum — src/lib.rs:15:9: "
    "assertion `left == right` failed: add(2, 2) must equal the expected sum"
    "%0A  left: 4%0A right: 5"
)
FAILING_SUMMARY = (
    "TEST LOG: test binaries: 1, passed: 1, failed: 1, ignored: 1, "
    "never finished: 0, errors: 1"
)
PANIC_MESSAGE = (
    "assertion `left == right` failed: add(2, 2) must equal the expected sum\n"
    "  left: 4\n right: 5"
)

# A target that fails to compile: rustc's error, then cargo's.  The lines after
# the first error are the site, the gutter and the source line.
RUSTC_ERROR = [
    "   Compiling sag2-json v0.3.0 (/home/runner/work/sag2-rs/sag2-rs/crates/sag2-json)",
    "error[E0433]: failed to resolve: use of undeclared crate or module `serde`",
    "  --> crates/sag2-json/src/lib.rs:3:5",
    "   |",
    "3  | use serde::Serialize;",
    "   |     ^^^^^ use of undeclared crate or module `serde`",
    "   |",
    "   = help: add `serde` as a dependency in Cargo.toml",
    "",
    "For more information about this error, try `rustc --explain E0433`.",
    "error: could not compile `sag2-json` (lib) due to 1 previous error",
]


def failing(binary: str = LIB) -> str:
    """One binary with a passing, a failing and an ignored test, then cargo's error."""
    return f"""\
     Running unittests src/lib.rs ({binary})

running 3 tests
test tests::is_ignored_by_default ... ignored, a placeholder the job does not run by default
test tests::adds_two_numbers ... ok
test tests::reports_a_mismatched_sum ... FAILED

failures:

---- tests::reports_a_mismatched_sum stdout ----
comparing add(2, 2) with 5

thread 'tests::reports_a_mismatched_sum' (193731) panicked at src/lib.rs:15:9:
{PANIC_MESSAGE}
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


failures:
    tests::reports_a_mismatched_sum

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.00s

error: test failed, to rerun pass `--lib`
"""


def many_failures(count: int) -> str:
    """`count` failing tests in one binary, each with its stdout block."""
    names = [f"tests::fails_{number:02d}" for number in range(count)]
    lines = [RUNNING, "", f"running {count} tests"]
    lines += [f"test {name} ... FAILED" for name in names]
    lines += ["", "failures:", ""]
    for name in names:
        lines += [
            f"---- {name} stdout ----",
            f"thread '{name}' (7) panicked at src/lib.rs:8:9:",
            f"assertion failed: {name}",
            "",
        ]
    lines += ["failures:"] + [f"    {name}" for name in names]
    lines += [
        "",
        f"test result: FAILED. 0 passed; {count} failed; 0 ignored; "
        "0 measured; 0 filtered out; finished in 0.01s",
        "",
        "error: test failed, to rerun pass `--lib`",
        "",
    ]
    return "\n".join(lines)


class AnnotatorTest(unittest.TestCase):
    def setUp(self) -> None:
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.log = Path(work.name) / "cargo-test.log"

    def annotate(self, capture: str | bytes) -> tuple[int, str]:
        """The script's exit status and what it printed for `capture`."""
        self.log.write_bytes(capture.encode("utf-8") if isinstance(capture, str) else capture)
        output = io.StringIO()
        with redirect_stdout(output):
            code = annotate_test_log.main([str(self.log)])
        return code, output.getvalue()

    def annotations(self, capture: str | bytes) -> list[str]:
        """The workflow commands for `capture`; the script exits 0."""
        code, output = self.annotate(capture)
        self.assertEqual(code, 0)
        return [line for line in output.splitlines() if line.startswith("::")]

    def test_a_failing_test_is_reported_with_its_panic_site_and_message(self) -> None:
        code, output = self.annotate(failing())
        self.assertEqual(code, 0)
        self.assertEqual(
            output.splitlines(), [FAILING_SUMMARY, CARGO_ERROR, FAILING_TEST]
        )
        self.assertNotIn("adds_two_numbers", output)

    def test_a_rustc_error_in_the_prelude_is_reported_with_the_lines_after_it(self) -> None:
        output = self.annotations("\n".join(RUSTC_ERROR) + "\n")
        self.assertEqual(
            output,
            [
                "::error::" + "%0A".join(RUSTC_ERROR[1:5]),
                "::error::" + RUSTC_ERROR[10],
            ],
        )
        self.assertNotIn(RUSTC_ERROR[5], "\n".join(output))

    def test_a_test_that_never_finished_is_named_with_its_label(self) -> None:
        capture = "\n".join(
            [
                f"     Running unittests src/lib.rs ({CORE})",
                "",
                "running 1 test",
                "test core::chunk::groups_a_document ... ",
            ]
        )
        self.assertFalse(capture.endswith("\n"))  # the last line has no newline
        code, output = self.annotate(capture)
        self.assertEqual(code, 0)
        self.assertEqual(
            output.splitlines(),
            [
                "TEST LOG: test binaries: 1, passed: 0, failed: 0, ignored: 0, "
                "never finished: 1, errors: 0",
                "::error::sag2_core: core::chunk::groups_a_document — never finished",
            ],
        )

    def test_the_test_the_default_harness_leaves_no_line_for_is_counted(self) -> None:
        # With more than one test thread the harness prints a test's line only
        # when the test ends: a hung test leaves the count of `running` unmet.
        capture = "\n".join(
            [
                f"     Running unittests src/lib.rs ({CORE})",
                "",
                "running 3 tests",
                "test core::chunk::quick_alpha ... ok",
                "test core::chunk::quick_beta ... ok",
                "",
            ]
        )
        self.assertEqual(
            self.annotations(capture),
            [
                "::error::sag2_core: 1 of 3 tests never finished — the log ends "
                "before its test result line"
            ],
        )

    def test_a_long_running_line_names_the_hung_test(self) -> None:
        # The harness writes `test <name> has been running for over 60 seconds`
        # on its own line; the test itself never printed a result line.
        capture = "\n".join(
            [
                f"     Running unittests src/lib.rs ({CORE})",
                "",
                "running 2 tests",
                "test core::chunk::quick_alpha ... ok",
                "test core::chunk::hangs has been running for over 60 seconds",
            ]
        )
        self.assertEqual(
            self.annotations(capture),
            ["::error::sag2_core: core::chunk::hangs — never finished"],
        )

    def test_a_long_running_line_then_its_result_is_not_unfinished(self) -> None:
        capture = "\n".join(
            [
                f"     Running unittests src/lib.rs ({CORE})",
                "",
                "running 1 test",
                "test core::chunk::slow has been running for over 60 seconds",
                "test core::chunk::slow ... ok",
                "",
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; "
                "0 filtered out; finished in 61.00s",
                "",
            ]
        )
        code, output = self.annotate(capture)
        self.assertEqual(code, 0)
        self.assertIn("never finished: 0", output)
        self.assertEqual(self.annotations(capture), [])

    def test_a_process_death_line_is_reported(self) -> None:
        cause = (
            f"  process didn't exit successfully: `{CORE} deep` "
            "(signal: 6, SIGABRT: process abort signal)"
        )
        capture = "\n".join(
            [
                f"     Running unittests src/lib.rs ({CORE})",
                "",
                "running 1 test",
                "",
                "thread 'core::deep' (194098) has overflowed its stack",
                "fatal runtime error: stack overflow, aborting",
                "error: test failed, to rerun pass `--lib`",
                "",
                "Caused by:",
                cause,
                "",
            ]
        )
        self.assertEqual(
            self.annotations(capture),
            [
                f"::error::error: test failed, to rerun pass `--lib`%0A%0ACaused by:%0A{cause}",
                "::error::sag2_core: 1 of 1 tests never finished — the log ends "
                "before its test result line",
                "::error::thread 'core::deep' (194098) has overflowed its stack",
                "::error::fatal runtime error: stack overflow, aborting",
                f"::error::{cause.strip()}",
            ],
        )
        self.assertIn("never finished: 1, errors: 4", self.annotate(capture)[1])

    def test_the_death_words_in_a_name_report_nothing(self) -> None:
        # Test names and crate names carry the words with underscores, where the
        # OS and cargo write spaces; a signal's name is spelled in capitals.
        passing = "\n".join(
            [
                "   Compiling signal-hook v0.3.18",
                "   Compiling os_error v1.0.0",
                RUNNING,
                "",
                "running 6 tests",
                "test exit_code_is_stable ... ok",
                "test a_killed_worker_is_terminated ... ok",
                "test stack_overflow_is_reported ... ok",
                "test out_of_memory_is_reported ... ok",
                "test signature_and_signal_handling ... ok",
                "test status_access_violation_maps_to_io_error ... ok",
                "",
                "test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; "
                "0 filtered out; finished in 0.01s",
                "",
                "   Doc-tests os_error",
                "",
            ]
        )
        self.assertEqual(self.annotations(passing), [])

    def test_windows_separators_an_exe_and_crlf_are_read(self) -> None:
        windows = failing("target\\debug\\deps\\sag2_json-1a2b3c4d5e6f7a8b.exe")
        self.assertEqual(
            self.annotations(windows.replace("\n", "\r\n") + "\r\n"),
            [CARGO_ERROR, FAILING_TEST],
        )

    def test_ansi_coloured_running_and_error_lines_are_read(self) -> None:
        link = "\x1b]8;;file:///home/runner/work/sag2-rs/target/debug/build/sag2_json\x07"
        running = f"{GREEN}     Running{RESET} unittests src/lib.rs ({link}{LIB}\x1b]8;;\x07)"
        coloured = failing().replace(
            RUNNING, running
        ).replace(CARGO_ERROR, f"{RED}error{RESET}: test failed, to rerun pass `--lib`")
        self.assertNotEqual(coloured, failing())
        self.assertEqual(self.annotations(coloured), [CARGO_ERROR, FAILING_TEST])

    def test_more_failures_than_the_limits_carry(self) -> None:
        # 25 failing tests and cargo's own error line: 26 entries for 20 messages.
        output = self.annotate(many_failures(25))[1].splitlines()
        self.assertEqual(
            output[0],
            "TEST LOG: test binaries: 1, passed: 0, failed: 25, ignored: 0, "
            "never finished: 0, errors: 1",
        )
        errors = [line for line in output if line.startswith("::error::")]
        warnings = [line for line in output if line.startswith("::warning::")]
        self.assertEqual(
            [line for line in output if line.startswith("::notice::")],
            ["::notice::(+6 entries not shown)"],
        )
        self.assertEqual((len(errors), len(warnings)), (10, 10))
        for command in errors + warnings:
            self.assertLessEqual(len(command) - len("::warning::"), 3500)
        first = (
            "::error::sag2_json: tests::fails_00 — src/lib.rs:8:9: "
            "assertion failed: tests::fails_00"
        )
        self.assertEqual(errors[1], first)  # cargo's error line is the first message
        self.assertEqual(errors[-1], first.replace("fails_00", "fails_08"))
        self.assertEqual(
            warnings[-1], first.replace("::error::", "::warning::").replace("fails_00", "fails_18")
        )

    def test_a_passing_log_annotates_nothing(self) -> None:
        passing = "\n".join(
            [
                f"{GREEN}   Compiling{RESET} serde_core v1.0.229",
                f"{GREEN}    Finished{RESET} `test` profile [unoptimized + debuginfo] "
                "target(s) in 2.14s",
                f"{GREEN}     Running{RESET} unittests src/lib.rs ({LIB})",
                "",
                "running 2 tests",
                "test float::tests::cpython_notation_thresholds ... ok",
                "test float::tests::cpython_special_values ... ok",
                "",
                "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; "
                "0 filtered out; finished in 0.00s",
                "",
                f"{GREEN}   Doc-tests{RESET} sag2_json",
                "",
                "running 1 test",
                "test crates/sag2-json/src/float.rs - float::py_repr (line 27) ... ok",
                "",
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; "
                "0 filtered out; finished in 0.06s",
                "",
            ]
        )
        code, output = self.annotate(passing)
        self.assertEqual(
            (code, output.splitlines()),
            (0, ["TEST LOG: test binaries: 2, passed: 3, failed: 0, ignored: 0, "
                 "never finished: 0, errors: 0"]),
        )

    def test_a_missing_argument_and_a_missing_file_exit_2(self) -> None:
        for arguments in ([], [str(self.log), "another"], [str(self.log)]):
            errors = io.StringIO()
            with redirect_stdout(errors), redirect_stderr(errors):
                code = annotate_test_log.main(arguments)
            self.assertEqual(code, 2)
            self.assertTrue(errors.getvalue())

    def test_what_a_failing_test_captured_is_not_cargoes_own_output(self) -> None:
        printed = failing().replace(
            "comparing add(2, 2) with 5", "error: the worker was killed: os error 8"
        )
        self.assertEqual(self.annotations(printed), [CARGO_ERROR, FAILING_TEST])

    def test_line_breaks_and_percent_signs_are_escaped(self) -> None:
        capture = failing().replace(PANIC_MESSAGE, "naïve café\n50% of the cases")
        self.assertEqual(
            self.annotations(capture),
            [
                CARGO_ERROR,
                "::error::sag2_json: tests::reports_a_mismatched_sum — src/lib.rs:15:9: "
                "naïve café%0A50%25 of the cases",
            ],
        )

    def test_a_message_keeps_six_non_empty_lines_and_600_characters(self) -> None:
        # Six non-empty lines after the panic site are kept and a seventh is
        # not: a Rust assert's failed `assert_eq!` puts the interesting field
        # four or five lines into its Debug dump.
        lines = [f"assertion failed: line {number}" for number in range(7)]
        capture = failing().replace(PANIC_MESSAGE, "\n".join(lines))
        self.assertEqual(
            self.annotations(capture),
            [
                CARGO_ERROR,
                "::error::sag2_json: tests::reports_a_mismatched_sum — "
                "src/lib.rs:15:9: " + "%0A".join(lines[:6]),
            ],
        )
        # A message cut at 600 characters marks the cut with an ellipsis.
        capture = failing().replace(PANIC_MESSAGE, "assertion failed: " + "x" * 2000)
        command = self.annotations(capture)[1]
        self.assertEqual(len(command.split("src/lib.rs:15:9: ")[1]), 600)
        self.assertTrue(command.endswith("…"))

    def test_an_undecodable_byte_is_replaced(self) -> None:
        capture = failing().encode("utf-8").replace(b"expected sum", b"expected\xffsum")
        self.assertEqual(
            self.annotations(capture),
            [CARGO_ERROR, FAILING_TEST.replace("expected sum", "expected\ufffdsum")],
        )

    def test_an_entry_longer_than_a_message_is_cut_not_dropped(self) -> None:
        error = "error[E0277]: the trait bound `u64: Termination` is not satisfied"
        commands = self.annotations(f"{error}\n  = note: " + "x" * 10000 + "\n")
        self.assertEqual(len(commands), 1)
        self.assertTrue(commands[0].startswith(f"::error::{error}%0A  = note: xxxxxxxx"))
        self.assertTrue(commands[0].endswith("…"))
        self.assertEqual(len(commands[0]), len("::error::") + 3500)

    def test_a_failed_doc_test_is_reported_under_its_documented_label(self) -> None:
        # Nothing panicked in a doc test that fails to compile: the block's own
        # lines are the message, and they are not rustc's error lines either.
        name = "crates/sag2-json/src/float.rs - float::py_repr (line 27)"
        capture = "\n".join(
            [
                "   Doc-tests sag2_json",
                "",
                "running 1 test",
                f"test {name} ... FAILED",
                "",
                "failures:",
                "",
                f"---- {name} stdout ----",
                "error[E0425]: cannot find function `py_repr` in this scope",
                "",
                "failures:",
                f"    {name}",
                "",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; "
                "0 filtered out; finished in 0.05s",
                "",
                "error: test failed, to rerun pass `--doc`",
                "",
            ]
        )
        self.assertEqual(
            self.annotations(capture),
            [
                "::error::error: test failed, to rerun pass `--doc`",
                f"::error::doc sag2_json: {name} — error[E0425]: cannot find function "
                "`py_repr` in this scope",
            ],
        )

    def test_a_failed_test_that_captured_nothing_is_still_named(self) -> None:
        capture = "\n".join(
            [
                RUNNING,
                "",
                "running 1 test",
                "test core::nothing_captured ... FAILED",
                "",
                "failures:",
                "    core::nothing_captured",
                "",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; "
                "0 filtered out; finished in 0.00s",
                "",
                "error: test failed, to rerun pass `--lib`",
                "",
            ]
        )
        self.assertEqual(
            self.annotations(capture),
            [CARGO_ERROR, "::error::sag2_json: core::nothing_captured — failed without "
                          "captured output"],
        )

    def test_a_running_line_a_failing_test_printed_is_not_a_section(self) -> None:
        # A CLI test that prints cargo-like output used to split the section in
        # two and replace the panic site with its own first line.
        nested = f"     Running unittests src/lib.rs ({CORE})"
        capture = "\n".join(
            [
                RUNNING,
                "",
                "running 2 tests",
                "test tests::passes ... ok",
                "test tests::prints_a_run ... FAILED",
                "",
                "failures:",
                "",
                "---- tests::prints_a_run stdout ----",
                "simulating a nested run:",
                nested,
                "thread 'tests::prints_a_run' (9) panicked at src/lib.rs:40:9:",
                "assertion failed: the nested line is output",
                "",
                "failures:",
                "    tests::prints_a_run",
                "",
                "test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; "
                "0 filtered out; finished in 0.00s",
                "",
                "error: test failed, to rerun pass `--lib`",
                "",
            ]
        )
        code, output = self.annotate(capture)
        self.assertEqual(code, 0)
        self.assertIn("TEST LOG: test binaries: 1, passed: 1, failed: 1", output)
        self.assertIn(
            "::error::sag2_json: tests::prints_a_run — src/lib.rs:40:9: "
            "assertion failed: the nested line is output",
            output,
        )
        self.assertIn(CARGO_ERROR, output)

    def test_a_carriage_return_inside_a_line_is_escaped(self) -> None:
        capture = failing().replace(
            PANIC_MESSAGE, "progress 50%\rrestart\rassertion failed"
        )
        commands = self.annotations(capture)
        entry = [command for command in commands if "reports_a_mismatched_sum" in command]
        self.assertEqual(len(entry), 1)
        self.assertIn("progress 50%25%0Drestart%0Dassertion failed", entry[0])
        for command in commands:
            self.assertNotIn("\r", command)

    def test_a_stdout_that_is_not_utf8_still_prints_the_message(self) -> None:
        # The real script as a process, with a one-byte stdout encoding as a
        # Windows pipe has: the message must come out as UTF-8, not as an error.
        self.log.write_text(failing().replace(PANIC_MESSAGE, "naïve café 中文 50%"), encoding="utf-8")
        environment = dict(os.environ, PYTHONIOENCODING="cp1252")
        completed = subprocess.run(
            [sys.executable, str(SCRIPT), str(self.log)],
            capture_output=True,
            env=environment,
            check=False,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr.decode("utf-8", "replace"))
        self.assertIn("src/lib.rs:15:9: naïve café 中文 50%25", completed.stdout.decode("utf-8"))


if __name__ == "__main__":
    unittest.main(verbosity=2)
