#!/usr/bin/env python3
"""The directory-corpus differential: `build --input <dir>` against the
reference's only tree walk.

The reference has no directory loader; the one place it walks a tree is
`build_enterprise_index.py` (audit finding 017): `sorted(source.rglob("*.txt"))`
(`:34`), every file read as bytes and recorded in `documents.jsonl` as
`{"document_id": position + 1, "source_id", "path", "sha256"}` (`:71-85`).
`pathlib` orders the paths component by component in code-point order
(`PurePath.__lt__`), which is also how the port's `PathBuf` orders them, so
`Guide/…` precedes `Guide-mirror/…`.

The fixture is the tree both port loaders test (`crates/*/src/corpus.rs`):
nested directories, a name with a space, a file symlink, a non-ASCII directory
and the `Guide` / `Guide-mirror` pair whose order a whole-string sort would
reverse.  Two port builds are run on it, because the two binaries prove
different things:

* `sag2-cli build --input <dir>` writes a materialised index, which carries no
  `source_files` row.  What it proves is the ordered `relpath` + digest list:
  the corpus fingerprint its `metadata.signature` records (the first element)
  is `sha256` over `relpath\\0sha256(bytes)\\n` for every row in build order, and
  must equal this script's computation of that formula over the reference's
  `documents.jsonl` rows.
* `sag2-bench build --input <dir> --source-dir <dir>` writes the contentless
  layout, so the bench loader's rows land in `source_files`; its
  `(document_id, path, sha256)` triples are compared with the reference's,
  element by element.

Not compared: the reference's own fingerprint (a size-and-mtime inventory,
different by definition) and the title (`<slug>` with hyphens as spaces, a
dataset convention; the port's is the file stem).

One directory symlink is then added and the three walks are run once more;
what each lists, or errors on, is asserted against what that side documents.

Reference environment: `sag2.py` imports `tiktoken` and `pyuca` at module level
and calls `hashlib.file_digest` (`:1048`, Python 3.11+), so the script runs in
a subprocess started through `reference.import_reference`, which stubs the two
and backports the third — the importer every other differential here uses.  A
run records in its output whether the backport was active, so it is never
mistaken for a native 3.11 run.  Nothing in the reference checkout is written.

Usage:

    python3 tools/differential/directory_corpus.py
    python3 tools/differential/directory_corpus.py --reference /path/to/SAG-Benchmark/sag2/scripts

Exit status: `0` every compared item agrees; `1` a divergence (each named
once); `3` the harness cannot proceed (missing binary or reference, a build
that failed on either side, a vacuous comparison).

This module imports no reference implementation at import time.
"""

from __future__ import annotations

import argparse
import hashlib
import itertools
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
DEFAULT_REFERENCE = REPO_ROOT.parent / "SAG-Benchmark" / "sag2" / "scripts"
DEFAULT_CLI = REPO_ROOT / "target" / "debug" / "sag2-cli"
DEFAULT_BENCH = REPO_ROOT / "target" / "debug" / "sag2-bench"
DEFAULT_OUT = REPO_ROOT / "target" / "differential-directory-corpus"

EXIT_OK = 0
EXIT_DIVERGENCE = 1
EXIT_HARNESS = 3

#: `(relative path, bytes)` of the fixture below `documents/`, in the order the
#: reference sorts it: components in code-point order, so `Guide` precedes
#: `Guide-mirror`.  `a06__latest.txt` is a symlink to
#: `Guide/nested/a04__detail.txt` (`LINK`) and shares its bytes.
DETAIL = b"Detail, read under its own name and under a06.\n"
FILES = (
    ("Guide/a02__readme.txt", b"Read this before the nested directories are walked.\n"),
    ("Guide/a03__deep notes.txt", b"A name with a space compares as one component.\n"),
    ("Guide/nested/a04__detail.txt", DETAIL),
    (
        "Guide-mirror/a07__mirror.txt",
        b"The mirror sorts after the guide: `Guide` precedes `Guide-mirror`.\n",
    ),
    ("a01__intro.txt", b"The directory corpus begins here.\n"),
    ("a06__latest.txt", DETAIL),
    ("文档/a05__说明.txt", "目录语料按路径分量排序。\n".encode()),
)
LINK = ("a06__latest.txt", "Guide/nested/a04__detail.txt")
#: The directory symlink the probe adds below `documents/`.
PROBE_LINK = ("shortcut", "Guide/nested")
#: What a run writes below `--out`; each is cleared before the run.
OUTPUTS = ("reference", "port", "bench", "reference-probe", "port-probe", "bench-probe")


class HarnessFailure(RuntimeError):
    """The harness cannot proceed (exit 3), as opposed to a divergence."""


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


# --------------------------------------------------------------------------
# Fixture


def write_fixture(dataset: Path) -> Path:
    """Write the tree below `dataset/documents` and the two files the reference
    script reads beside it; return `documents`."""
    documents = dataset / "documents"
    for path, data in FILES:
        file = documents / path
        file.parent.mkdir(parents=True, exist_ok=True)
        if path == LINK[0]:
            file.symlink_to(LINK[1])
        else:
            file.write_bytes(data)
    # `:35-38` counts the `.txt` files against the manifest; `:52` reads the
    # release.  `:129` reads the questions after the build, and no question
    # refers to this tree, so the file is empty.
    manifest = {"release": "sag2-differential-directory-corpus", "extraction": {"documents": len(FILES)}}
    (dataset / "download_manifest.json").write_text(json.dumps(manifest) + "\n", encoding="utf-8")
    (dataset / "questions.jsonl").write_text("", encoding="utf-8")
    return documents


def fingerprint(rows: list[tuple]) -> str:
    """The loaders' documented formula over `(document_id, path, sha256)` rows
    in order: `sha256` of `relpath\\0sha256\\n` for every row."""
    return sha256("".join(f"{path}\x00{digest}\n" for _, path, digest in rows).encode())


# --------------------------------------------------------------------------
# Reference side (the implementation is imported in the subprocess only)


#: Starts `build_enterprise_index.py` through the harness's importer, then runs
#: the script itself, unchanged, with the command line it documents.
BOOTSTRAP = """\
import runpy, sys
sys.path.insert(0, sys.argv[1])
import reference
reference.import_reference(sys.argv[2])
script, *arguments = sys.argv[3:]
sys.argv = [script, *arguments]
runpy.run_path(script, run_name="__main__")
"""


def last_line(text: str) -> str:
    lines = [line for line in text.splitlines() if line.strip()]
    return lines[-1] if lines else "(no output)"


def reference_walk(scripts: Path, dataset: Path, out: Path) -> dict:
    """Run the reference's tree walk on `dataset`: its `(document_id, path,
    sha256)` rows from `documents.jsonl`, or the error it stopped with."""
    script = scripts / "build_enterprise_index.py"
    if not (script.is_file() and (scripts / "sag2.py").is_file()):
        raise HarnessFailure(f"{scripts} is not the reference's scripts directory")
    completed = subprocess.run(
        [
            sys.executable,
            "-c",
            BOOTSTRAP,
            str(HERE),
            str(scripts),
            str(script),
            "--dataset-dir",
            str(dataset),
            "--output-dir",
            str(out),
            "--index-path",
            str(out / "index.sqlite"),
            "--index-workers",
            "1",
        ],
        capture_output=True,
        text=True,
        errors="replace",
        check=False,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
    )
    # `import_reference` prints the environment line before the script runs;
    # the first walk's is relayed, once.
    import reference  # noqa: PLC0415 - the harness's importer, no reference implementation

    environment = next(
        (line for line in completed.stdout.splitlines() if line.startswith(reference.ENVIRONMENT_PREFIX)),
        None,
    )
    mapping = out / "documents.jsonl"
    if completed.returncode != 0:
        return {"exit": completed.returncode, "environment": environment, "rows": None, "fingerprint": None, "documents": None, "error": last_line(completed.stderr)}
    if not mapping.is_file():
        raise HarnessFailure(f"the reference exited 0 without writing {mapping}")
    with mapping.open(encoding="utf-8") as stream:
        records = [json.loads(line) for line in stream if line.strip()]
    rows = [(record["document_id"], record["path"], record["sha256"]) for record in records]
    return {"exit": 0, "environment": environment, "rows": rows, "fingerprint": None, "documents": None, "error": None}


# --------------------------------------------------------------------------
# Port side


def read_index(index: Path) -> tuple[list[tuple], str]:
    """The `source_files` rows in `document_id` order — none for a materialised
    index — and the corpus fingerprint, the first element of `metadata.signature`."""
    db = sqlite3.connect(f"file:{index}?mode=ro", uri=True)
    try:
        materialised = db.execute(
            "SELECT 1 FROM sqlite_master WHERE name = 'source_files'"
        ).fetchone() is None
        rows = (
            []
            if materialised
            else db.execute(
                "SELECT document_id, path, sha256 FROM source_files ORDER BY document_id"
            ).fetchall()
        )
        corpus_fingerprint = json.loads(
            db.execute("SELECT signature FROM metadata").fetchone()[0]
        )[0]
    finally:
        db.close()
    return rows, corpus_fingerprint


def run_port(binary: Path, arguments: list[str], index: Path) -> dict:
    """Run one port build: its exit status, the `source_files` rows and the
    fingerprint of `index`, or the line it stopped with."""
    if not binary.is_file():
        raise HarnessFailure(f"{binary} is missing: cargo build -p sag2-cli -p sag2-bench")
    completed = subprocess.run(
        [str(binary), "build", *arguments],
        capture_output=True,
        text=True,
        errors="replace",
        check=False,
    )
    if completed.returncode != 0:
        return {
            "exit": completed.returncode,
            "rows": None,
            "fingerprint": None,
            "documents": None,
            "error": last_line(completed.stderr or completed.stdout),
        }
    if not index.is_file():
        raise HarnessFailure(f"{binary.name} exited 0 without writing {index}")
    rows, corpus_fingerprint = read_index(index)
    # The CLI reports how many corpus rows it loaded; a materialised index
    # deduplicates them, so the count is not recoverable from the index.
    reported = re.search(r"^documents:\s+(\d+)\s*$", completed.stdout, re.MULTILINE)
    return {
        "exit": 0,
        "rows": rows,
        "fingerprint": corpus_fingerprint,
        "documents": int(reported[1]) if reported else None,
        "error": None,
    }


def cli_walk(cli: Path, documents: Path, out: Path) -> dict:
    """`sag2-cli build --input <dir>`: a materialised index, so no
    `source_files` row; the corpus fingerprint is what it proves."""
    index = out / "index.sqlite"
    return run_port(cli, ["--input", str(documents), "--output", str(index)], index)


def bench_walk(bench: Path, documents: Path, out: Path) -> dict:
    """`sag2-bench build --input <dir> --source-dir <dir>`: the contentless
    layout, so the loader's rows land in `source_files`.  One repeat is the
    warmup alone, built into `<out>/r0`."""
    return run_port(
        bench,
        [
            "--input",
            str(documents),
            "--source-dir",
            str(documents),
            "--output",
            str(out),
            "--repeat",
            "1",
        ],
        out / "r0" / "index.sqlite",
    )


# --------------------------------------------------------------------------
# Comparison


def divergences(
    reference: list[tuple], bench: list[tuple], expected_fingerprint: str, cli_fingerprint: str
) -> list[str]:
    """Every difference, each named once: a `source_files` row of the bench
    against the reference's, and the CLI's fingerprint against the formula over
    the reference's rows."""
    found = []
    for expected, actual in itertools.zip_longest(reference, bench):
        if expected is None or actual is None:
            side, row = ("reference", expected) if actual is None else ("port", actual)
            found.append(f"source_files: a row on the {side} side only: {row}")
            continue
        _, path, digest = expected
        # One line per row, naming its path: a row under another path is the
        # finding; its digest differing follows from that and is not repeated.
        if expected[0] != actual[0]:
            found.append(
                f"source_files[{path!r}].document_id: expected={expected[0]} actual={actual[0]}"
            )
        if path != actual[1]:
            found.append(
                f"source_files[{path!r}].path: expected={path!r} actual={actual[1]!r}"
            )
        elif digest != actual[2]:
            found.append(f"source_files[{path!r}].sha256: expected={digest} actual={actual[2]}")
    if cli_fingerprint != expected_fingerprint:
        found.append(
            f"metadata.signature[0] (sag2-cli): expected={expected_fingerprint} actual={cli_fingerprint}"
        )
    return found


def describe(walk: dict) -> str:
    """One line on what a walk did, for the probe's record."""
    if walk["error"] is not None:
        return f"exit {walk['exit']}: {walk['error']}"
    if walk["rows"]:
        paths = ", ".join(path for _, path, _ in walk["rows"])
        return f"exit 0, {len(walk['rows'])} row(s): {paths}"
    reported = f", the command reported {walk['documents']} document(s)" if walk["documents"] is not None else ""
    return f"exit 0, no source_files row (a materialised index){reported}, fingerprint {walk['fingerprint']}"


def linked_listing(reference: list[tuple]) -> list[tuple]:
    """The listing `sag2-cli`'s loader documents for the tree with `PROBE_LINK`:
    the reference's rows plus every file under the link's target, listed again
    under the link, in path-component order."""
    target = PROBE_LINK[1] + "/"
    linked = [
        (None, f"{PROBE_LINK[0]}/{path[len(target):]}", digest)
        for _, path, digest in reference
        if path.startswith(target)
    ]
    return sorted([*reference, *linked], key=lambda row: row[1].split("/"))


def probe(
    scripts: Path, cli: Path, bench: Path, dataset: Path, documents: Path, out: Path, reference: list[tuple]
) -> tuple[list[str], list[str]]:
    """Add `documents/shortcut -> Guide/nested`, run the three walks once more
    and return what each did, then every divergence from what each documents:

    * the reference's `rglob` does not descend a directory symlink, so its
      rows are the plain tree's: neither the link nor a file under it;
    * `sag2-bench` takes the link for a file and cannot read it ("Is a
      directory"), so the build exits 3 (`main.rs`, `Failure::Runtime`);
    * `sag2-cli` follows the link, so its fingerprint is the documented
      formula over [`linked_listing`].
    """
    (documents / PROBE_LINK[0]).symlink_to(PROBE_LINK[1])
    walks = {
        "reference": reference_walk(scripts, dataset, out / "reference-probe"),
        "sag2-cli": cli_walk(cli, documents, out / "port-probe"),
        "sag2-bench": bench_walk(bench, documents, out / "bench-probe"),
    }
    record = [
        f"probe: {PROBE_LINK[0]} -> {PROBE_LINK[1]} added below documents (a directory symlink); "
        "each walk is asserted against what its side documents",
        *(f"  {side + ':':<12}{describe(walk)}" for side, walk in walks.items()),
    ]
    found = []
    first, port, rows = walks["reference"], walks["sag2-cli"], walks["sag2-bench"]
    if first["error"] is not None:
        found.append(f"the directory symlink: the reference walk failed: {describe(first)}")
    else:
        under_link = [
            path
            for _, path, _ in first["rows"]
            if path == PROBE_LINK[0] or path.startswith(PROBE_LINK[0] + "/")
        ]
        if under_link:
            found.append(f"the directory symlink: the reference lists {', '.join(under_link)}")
    if rows["exit"] != 3:
        found.append(f"the directory symlink: sag2-bench exit {rows['exit']}, expected 3: {describe(rows)}")
    if port["error"] is not None:
        found.append(f"the directory symlink: sag2-cli failed: {describe(port)}")
    else:
        expected = fingerprint(linked_listing(reference))
        if port["fingerprint"] != expected:
            found.append(
                f"metadata.signature[0] (sag2-cli) with the directory symlink: expected={expected} actual={port['fingerprint']}"
            )
    return record, found


# --------------------------------------------------------------------------
# Entry points


def differential(scripts: Path, cli: Path, bench: Path, out: Path) -> int:
    for name in OUTPUTS:
        shutil.rmtree(out / name, ignore_errors=True)
    with tempfile.TemporaryDirectory(prefix="sag2-directory-corpus-") as temporary:
        dataset = Path(temporary)
        documents = write_fixture(dataset)
        reference = reference_walk(scripts, dataset, out / "reference")
        # The environment line `import_reference` printed in the subprocess, relayed once.
        if reference["environment"]:
            print(reference["environment"])
        port = cli_walk(cli, documents, out / "port")
        rows = bench_walk(bench, documents, out / "bench")
        for side, walk in (("reference", reference), ("sag2-cli", port), ("sag2-bench", rows)):
            if walk["error"] is not None:
                raise HarnessFailure(f"the {side} build failed (exit {walk['exit']}): {walk['error']}")
        if not reference["rows"] or not rows["rows"]:
            raise HarnessFailure("a vacuous comparison: no row on the reference or the sag2-bench side")
        expected = fingerprint(reference["rows"])
        found = divergences(reference["rows"], rows["rows"], expected, port["fingerprint"])
        print(f"reference: {len(reference['rows'])} row(s) from documents.jsonl")
        print(f"sag2-cli: fingerprint {port['fingerprint']} (metadata.signature[0]; a materialised index carries no source_files)")
        print(f"sag2-bench: {len(rows['rows'])} source_files row(s)")
        print(f"documented formula over the reference's rows: {expected}")
        record, probed = probe(scripts, cli, bench, dataset, documents, out, reference["rows"])
        for line in record:
            print(line)
        found.extend(probed)
        for divergence in found:
            print(f"DIVERGENCE {divergence}")
        if found:
            print(f"directory-corpus: FAIL - {len(found)} divergence(s)")
            return EXIT_DIVERGENCE
        print(f"directory-corpus: OK - {len(reference['rows'])} triple(s) and the fingerprint agree; the directory symlink behaves as each side documents")
        return EXIT_OK


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--reference", type=Path, default=DEFAULT_REFERENCE)
    parser.add_argument("--sag2-cli", type=Path, default=DEFAULT_CLI)
    parser.add_argument("--sag2-bench", type=Path, default=DEFAULT_BENCH)
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT)
    args = parser.parse_args(argv)
    try:
        return differential(args.reference, args.sag2_cli, args.sag2_bench, args.out)
    except HarnessFailure as error:
        print(f"directory-corpus: HARNESS: {error}", file=sys.stderr)
        return EXIT_HARNESS
    except (OSError, sqlite3.Error, KeyError, TypeError, ValueError, IndexError) as error:
        print(
            f"directory-corpus: HARNESS: {type(error).__name__}: {error}",
            file=sys.stderr,
        )
        return EXIT_HARNESS


if __name__ == "__main__":
    raise SystemExit(main())
