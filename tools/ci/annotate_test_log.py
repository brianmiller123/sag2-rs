#!/usr/bin/env python3
"""Annotations for the `test` job: what its `cargo test` log holds, readable without admin rights.

    python3 tools/ci/annotate_test_log.py <log-file>

The `test` job pipes `cargo test --workspace --locked` through `tee`, and runs
this script on the capture after the step failed or was cancelled.  A job log
needs admin rights on the repository to download and a check's annotations do
not, so the script prints what the log knows as workflow commands: one human
line, then `::error::`, `::warning::` and `::notice::` messages.

Exit 0 once it reported — a log with nothing to report gets the human line and
no annotation — and 2 for a missing argument or an unreadable log.  The
standard library only, on any CPython 3.8 or newer: the three runner images
ship different interpreters and the job installs none.

The capture is read as UTF-8 (an undecodable byte becomes U+FFFD), without
ANSI escape sequences and without a trailing carriage return on a line, so the
same rules read it from Linux, macOS and Windows.  A line `Running <target>
(<path>)` or `Doc-tests <name>` begins a section, labelled by its binary — the
path's file name without `.exe` and without cargo's `-<hex>` suffix, so
`sag2_json` or `source_dir`, or `doc <name>` — and what precedes the first
section is cargo's own output.

Reported, in this order:

* cargo's and rustc's error lines — `error`, `error: …`, `error[E…]: …` at the
  start of a line, outside what a failing test captured — each with up to three
  following lines;
* the tests that never finished, each with its section's label: every
  `test <name> ... ` with no result, `test <name> has been running for over N
  seconds` (the harness reports a test that outlived its minute), and where a
  section ends without its `test result:` line, the tests of its
  `running N tests` that printed no line at all (unless it runs with
  `--test-threads=1`, the harness prints a test's line only when the test ends,
  so a hung test may leave no name behind);
* the lines that show a process died rather than failed: a signal, a `SIG…`
  name, `exit code`, `STATUS_…`, a `0x…` status, `os error`, a stack overflow,
  an access violation, out of memory, `killed`, `terminated`;
* each failed test as `<label>: <test> — <location>: <message>`: the location
  is the `panicked at <file>:<line>:<column>:` site and the message up to six
  non-empty lines after it, 600 characters at most.

The human line counts the test binaries (the sections), the passed, failed and
ignored of their `test result:` lines, the tests that never finished, and the
errors — the error lines and the process-death lines.

A message carries no line break: `%` is written `%25` and a line break `%0A`,
and it names no `title` or `file`.  Ten messages are errors and the next ten
warnings, 3 500 characters each, inside what GitHub accepts for a step; an
entry longer than a message is cut, not dropped; what still does not fit is
counted in a last message, `(+N entries not shown)`.

Tests: `python3 tools/ci/test_annotate_test_log.py`.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path
from typing import NamedTuple

ERROR_CONTEXT = 3  # the lines reported after cargo's or rustc's error line
MESSAGE_LINES = 6  # the non-empty lines reported after a panic site
MESSAGE_CHARS = 600  # a failed test's message, before the label and the site
MAX_MESSAGES = 10  # of each kind, errors then warnings
MAX_CHARS = 3500  # an encoded message, after `%25` and `%0A`

ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\n]*\x07")
RUNNING = re.compile(r"^\s*Running .+ \(([^)]+)\)\s*$")
DOC_TESTS = re.compile(r"^\s*Doc-tests (\S+)\s*$")
RUNNING_COUNT = re.compile(r"^running (\d+) tests?\b")
RESULT = re.compile(r"^test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored")
TEST = re.compile(r"^test (.+?) \.\.\. ?(.*)$")
LONG_RUNNING = re.compile(r"^test (.+?) has been running for over \d+ seconds$")
STDOUT_BLOCK = re.compile(r"^---- (.+) stdout ----$")
PANIC = re.compile(r"panicked at (.+?):(\d+):(\d+):")
BOILERPLATE = re.compile(r"^\s*(note: run with `RUST_BACKTRACE|stack backtrace:)")
ERROR_LINE = re.compile(r"^error(?::|\[[^\]]+\]:|$)")
DEATH = re.compile(
    r"\bsignal:?\s*\d+"  # cargo: `(signal: 6, SIGABRT: process abort signal)`
    r"|(?-i:\bSIG[A-Z0-9]{2,}\b)"  # a signal's name, spelled as the OS spells it
    r"|\bexit code\b"
    r"|(?-i:\bSTATUS_[A-Z_]+\b)"  # a Windows NTSTATUS name
    r"|\b0xc[0-9a-f]{7}\b"  # an NTSTATUS error code, `0xC0000005`
    r"|\bos error\b"
    r"|\bstack overflow\b|\boverflowed (?:its|the) stack\b"
    r"|\baccess violation\b"
    r"|\bout of memory\b|\bmemory allocation of \d+ bytes failed\b"
    r"|\bkilled\b|\bterminated\b",
    re.IGNORECASE,
)


class Section(NamedTuple):
    label: str
    declared: int | None  # the `running N tests` count, when the binary printed it
    results: tuple[int, int, int]  # passed, failed, ignored of the `test result:` line
    failed: list[str]  # `test <name> ... FAILED`, in order
    unfinished: list[str]  # `test <name> ... ` with no result, in order
    printed: int  # the test lines that carry a result
    finished: bool  # the binary printed its `test result:` line
    blocks: dict[str, tuple[str, str]]  # test name -> (location, message)

    def silent(self) -> int:
        """The tests of `running N tests` that printed no line before the binary ended."""
        if self.finished or self.declared is None:
            return 0
        return max(self.declared - self.printed - len(self.unfinished), 0)


class Report(NamedTuple):
    binaries: int
    passed: int
    failed: int
    ignored: int
    unfinished: int
    errors: int
    entries: list[str]  # what the annotations carry, in the order they are reported


def read_lines(path: Path) -> list[str]:
    """The capture's lines: UTF-8 with an undecodable byte replaced, without ANSI
    escape sequences, without a trailing carriage return, and with no empty line
    after a final newline — so the last line may be a test's unfinished one."""
    text = ANSI.sub("", path.read_bytes().decode("utf-8", errors="replace"))
    lines = text.split("\n")
    if lines[-1] == "":
        lines.pop()
    return [line.rstrip("\r") for line in lines]


def label_of(path: str) -> str:
    """A test binary's label: the last name of its path, `/` or `\\` separated,
    without `.exe` and without cargo's `-<hex>` suffix."""
    name = re.split(r"[\\/]", path)[-1]
    if name.lower().endswith(".exe"):
        name = name[:-4]
    return re.sub(r"-[0-9a-f]+$", "", name)


def split_sections(
    lines: list[str], captured: list[bool]
) -> list[tuple[str, list[str]]]:
    """The capture by test binary and doc-test run: `(label, lines)` pairs,
    the `Running` or `Doc-tests` line included; the prelude is left out.  A
    `Running` line a failing test printed is part of its capture, not a
    boundary."""
    sections: list[tuple[str, list[str]]] = []
    for index, line in enumerate(lines):
        running = None if captured[index] else RUNNING.match(line)
        doc = None if captured[index] else DOC_TESTS.match(line)
        if running:
            sections.append((label_of(running.group(1)), []))
        elif doc:
            sections.append((f"doc {doc.group(1)}", []))
        if sections:
            sections[-1][1].append(line)
    return sections


def outcome(rest: str) -> str:
    """The result printed after a test line's dots — `ok`, `FAILED` or `ignored`,
    without the time in parentheses or the reason after `ignored,` — or an empty
    string when none is printed."""
    return rest.partition(",")[0].partition("(")[0].strip()


def block_ends_at(lines: list[str], index: int) -> bool:
    """Whether `lines[index]` is the first line after an open stdout block: the
    next block, the `failures:` list, or a blank line before either or before
    another blank line."""
    line = lines[index]
    if STDOUT_BLOCK.match(line) or line == "failures:":
        return True
    if line:
        return False
    following = lines[index + 1] if index + 1 < len(lines) else ""
    return (
        following in ("", "failures:")
        or bool(STDOUT_BLOCK.match(following))
        or bool(RESULT.match(following))
    )


def cut(text: str, limit: int) -> str:
    """`text` with at most `limit` characters; an ellipsis marks a cut."""
    return text if len(text) <= limit else f"{text[:limit - 1]}…"


def failure_message(lines: list[str]) -> tuple[str, str]:
    """A failed test's `(location, message)` from its captured output: the
    `panicked at <file>:<line>:<column>:` site and up to six non-empty lines
    after it, the harness's backtrace note left out, or the first such lines
    when nothing panicked there."""
    start = 0
    location = ""
    for index, line in enumerate(lines):
        panic = PANIC.search(line)
        if panic:
            location = f"{panic.group(1)}:{panic.group(2)}:{panic.group(3)}"
            start = index + 1
            break
    kept = [
        line
        for line in lines[start:]
        if line.strip() and not BOILERPLATE.match(line)
    ][:MESSAGE_LINES]
    return location, cut("\n".join(kept), MESSAGE_CHARS)


def stdout_blocks(lines: list[str]) -> tuple[dict[str, tuple[str, str]], list[bool]]:
    """The failing tests' captured output: each block's `(location, message)` by
    test name, and which lines a block captured."""
    blocks: dict[str, tuple[str, str]] = {}
    captured = [False] * len(lines)
    index = 0
    while index < len(lines):
        header = STDOUT_BLOCK.match(lines[index])
        if not header:
            index += 1
            continue
        end = index + 1
        while end < len(lines) and not block_ends_at(lines, end):
            end += 1
        for inner in range(index + 1, end):
            captured[inner] = True
        blocks[header.group(1)] = failure_message(lines[index + 1 : end])
        index = end
    return blocks, captured


def parse_section(label: str, lines: list[str]) -> Section:
    """What one test binary's or doc-test run's output says about its tests."""
    blocks, captured = stdout_blocks(lines)
    declared = None
    results = (0, 0, 0)
    failed: list[str] = []
    unfinished: list[str] = []
    printed = 0
    finished = False
    for index, line in enumerate(lines):
        if captured[index]:
            continue
        count, result, test = RUNNING_COUNT.match(line), RESULT.match(line), TEST.match(line)
        long_running = LONG_RUNNING.match(line)
        if count:
            declared = int(count.group(1))
        elif result:
            results = (int(result.group(2)), int(result.group(3)), int(result.group(4)))
            finished = True
        elif long_running:
            # The harness reports a test that outlives its one-minute patience
            # on a line of its own; a test that hangs has no other line left.
            unfinished.append(long_running.group(1))
        elif test:
            verdict = outcome(test.group(2))
            if verdict == "FAILED":
                failed.append(test.group(1))
            if verdict in ("ok", "FAILED", "ignored"):
                printed += 1
                if test.group(1) in unfinished:
                    unfinished.remove(test.group(1))
            else:
                unfinished.append(test.group(1))
    return Section(
        label, declared, results, failed, unfinished, printed, finished, blocks
    )


def error_lines(lines: list[str], captured: list[bool]) -> list[str]:
    """cargo's and rustc's own error lines, each with up to three following lines."""
    return [
        "\n".join(lines[index : index + 1 + ERROR_CONTEXT]).rstrip("\n")
        for index, line in enumerate(lines)
        if not captured[index] and ERROR_LINE.match(line)
    ]


def process_deaths(lines: list[str], captured: list[bool]) -> list[str]:
    """The lines that show a process died rather than failed."""
    return [
        line.strip()
        for index, line in enumerate(lines)
        if not captured[index] and DEATH.search(line)
    ]


def unfinished_entries(section: Section) -> list[str]:
    """The tests that never finished in `section`, by name where the log has one."""
    entries = [f"{section.label}: {name} — never finished" for name in section.unfinished]
    silent = section.silent()
    if silent:
        entries.append(
            f"{section.label}: {silent} of {section.declared} tests never finished — "
            "the log ends before its test result line"
        )
    return entries


def failure_entries(section: Section) -> list[str]:
    """Each failed test with what its stdout block says, by the order the FAILED
    lines came in; a block without its FAILED line is reported too."""
    entries = []
    for name in section.failed + [name for name in section.blocks if name not in section.failed]:
        location, message = section.blocks.get(name, ("", ""))
        what = f"{location}: {message}" if location and message else location or message
        entries.append(f"{section.label}: {name} — {what or 'failed without captured output'}")
    return entries


def report(lines: list[str]) -> Report:
    """The human line's numbers and the entries the annotations carry."""
    _, captured = stdout_blocks(lines)
    sections = [
        parse_section(label, body) for label, body in split_sections(lines, captured)
    ]
    errors = error_lines(lines, captured)
    deaths = process_deaths(lines, captured)
    return Report(
        len(sections),
        sum(section.results[0] for section in sections),
        sum(section.results[1] for section in sections),
        sum(section.results[2] for section in sections),
        sum(len(section.unfinished) + section.silent() for section in sections),
        len(errors) + len(deaths),
        errors
        + [entry for section in sections for entry in unfinished_entries(section)]
        + deaths
        + [entry for section in sections for entry in failure_entries(section)],
    )


def message(entry: str) -> str:
    """An entry as one message: no line break, no bare `%`, at most `MAX_CHARS`
    characters; a cut entry is shortened to the edge of its last `%XX` escape."""
    text = entry.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
    if len(text) <= MAX_CHARS:
        return text
    kept = text[: MAX_CHARS - 1]
    while kept.endswith("%") or kept[-2] == "%":
        kept = kept[:-1]
    return f"{kept}…"


def annotations(entries: list[str]) -> list[str]:
    """The workflow commands: ten errors, ten warnings, then a notice counting the rest."""
    commands = []
    for kind, entry in zip(["error"] * MAX_MESSAGES + ["warning"] * MAX_MESSAGES, entries):
        commands.append(f"::{kind}::{message(entry)}")
    rest = len(entries) - len(commands)
    if rest > 0:
        commands.append(f"::notice::(+{rest} entries not shown)")
    return commands


def main(argv: list[str] | None = None) -> int:
    arguments = sys.argv[1:] if argv is None else argv
    name = Path(__file__).name
    if len(arguments) != 1:
        print(f"usage: {name} <log-file>", file=sys.stderr)
        return 2
    try:
        lines = read_lines(Path(arguments[0]))
    except OSError as error:
        print(f"{name}: {arguments[0]}: {error.strerror or error}", file=sys.stderr)
        return 2
    found = report(lines)
    if not lines:
        print("TEST LOG: empty")
        return 0
    print(
        f"TEST LOG: test binaries: {found.binaries}, passed: {found.passed}, "
        f"failed: {found.failed}, ignored: {found.ignored}, "
        f"never finished: {found.unfinished}, errors: {found.errors}"
    )
    for command in annotations(found.entries):
        print(command)
    return 0


if __name__ == "__main__":
    # A panic message may hold any character; a stdout that is not UTF-8 (a pipe
    # on Windows) must not turn one into an encoding error.
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    raise SystemExit(main())
