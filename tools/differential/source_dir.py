#!/usr/bin/env python3
"""The `source_dir` (contentless) differential: reference and port, both ways.

The reference builds a contentless index from a small checked-in corpus and
queries it; the port reads the **same database** and its rows are compared with
the reference's.  The reverse direction then builds the index with the port and
compares its rows (and the reference's reads over them) with the reference's
build, so both the write and the read side are cross-implementation evidence.

Everything compared is a `chunks` row, a `source_files` row, an
`index_statistics` value, a `metadata.signature` element or a hop-0 read result:
the DOM of each chunk (id, document, title, heading, spans, characters, source
id) and the **sha256 of the body the reader materialised**.  Whole-file bytes are
out of scope: the reference stores the absolute source path in
`metadata.signature`, so two builds of the same tree in different directories
cannot be byte-identical by design.

The mutation battery changes one thing at a time (a source byte, a deletion, a
truncation, non-UTF-8 bytes with a matching digest, out-of-range/inverted/
negative spans, a missing `source_files` row, the recorded digest) and asserts
**both** sides report an error instead of serving a chunk the source cannot
produce — with one documented exception: Python's `source[start:end]` clamps or
negatively indexes malformed spans, so there the port refuses
(`source_spans`/`malformed_row`) and the reference's silently invented body is
recorded as `reference_lossy` and asserted to differ from the row's own content.

A freshness check then rewrites one source file **between two queries in one
`dump` process** (through a FIFO): the first query serves the original body, the
second must re-read, see the changed digest and report `source_changed`.  That
pins the cache scope to one public query — hoisting the materialiser into the
pool would serve a stale body and fail this check.

The fixture tree carries a combining mark (`e` + U+0301), CRLF newlines and a
two-paragraph document whose chunk has three non-adjacent spans (the last gap is
a repeated heading, not `"\n\n"`), so the committed bodies pin code-point
slicing (not graphemes or bytes), `\r` preservation and the `"\n\n"` span join —
and a reader that sliced `start_char..end_char` instead of the spans would serve
different bytes for that chunk.

Usage:

    python3 tools/differential/source_dir.py                 # differential run
    python3 tools/differential/source_dir.py --export-golden tools/differential/golden-source
    python3 tools/differential/source_dir.py --out /tmp/source-dir

Exit status: `0` every compared item agrees and every probe was caught; `1` a
divergence (named once); `3` the harness cannot proceed (missing binary or
reference, a build/query failure, a vacuous comparison).

The module is imported by `ci_check.py --source-golden`, so it imports **no**
reference implementation at import time: `reference.py`/`query_reference.py` are
imported inside the reference functions only.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
DEFAULT_REFERENCE = REPO_ROOT.parent / "SAG-Benchmark" / "sag2" / "scripts"
DEFAULT_BENCH = REPO_ROOT / "target" / "debug" / "sag2-bench"
DEFAULT_OUT = REPO_ROOT / "target" / "differential-source"

EXIT_OK = 0
EXIT_DIVERGENCE = 1
EXIT_HARNESS = 3

#: Read parameters.  `limit 100` is the search default; `max_hops 0` keeps the
#: comparison on hop-0 retrieval (the reader's surface), and the empty
#: `excluded` set is what a first search sends.
LIMIT = 100
MAX_HOPS = 0

#: `chunk_chars` both builds use.  Small enough that a short file yields several
#: chunks, so "one read per document per query" and multi-chunk documents are
#: exercised by the fixture itself.
CHUNK_CHARS = 512

FORMAT = 1

#: The source tree.  Paths are relative to it; the corpus rows name them.
SOURCES = {
    "guide.md": (
        "---\n"
        "title: Guide\n"
        "---\n"
        "\n"
        "# Release gate\n"
        "\n"
        "The release gate compares every byte of the corpus against the index. "
        "A gate that never compares content is a gate in name only.\n"
        "\n"
        "## Evidence\n"
        "\n"
        "The evidence list names the probe, the query and the row it found. "
        "Keep it short, keep it exact, and rebuild the index when a source "
        "changes.\n"
    ),
    "notes.txt": (
        "Field notes for the release gate.\n"
        "\n"
        "The corpus is small on purpose. Every line matters, every byte counts, "
        "and a truncated file is never a smaller document.\n"
    ),
    "config.toml": '[release]\ngate = "byte-exact"\nworkers = 4\nmode = "strict"\n',
    "notes/inner.md": (
        "# Inner\n"
        "\n"
        "A nested path proves the source tree join: notes/inner.md is two "
        "segments deep.\n"
    ),
    "語料.txt": (
        "検索の品質は語料に依存する。"
        "この索引は内容を持たず、読み取りのたびに原本から本文を組み立てる。"
        "改変された原本は必ず拒否される。\n"
    ),
    "astral.md": "# Astral\n\n𝔘𝔫𝔦𝔠𝔬𝔡𝔢 beyond the basic plane stays intact. 🚀\n",
    # A combining mark after its base: the body must keep the two code points
    # (no NFC folding), and the reader must slice code points, not graphemes.
    "combining.md": (
        "# Combining\n"
        "\n"
        "The cafe\u0301 gate keeps a combining mark: e\u0301 is two code points, "
        "never one precomposed character.\n"
    ),
    # CRLF newlines: the body must keep the `\r`, so a newline-translating
    # slicer or line re-joiner changes the digest.
    "crlf.md": (
        "# CRLF\r\n"
        "\r\n"
        "The gate keeps its carriage returns:\r\n"
        "a translated newline would change every body.\r\n"
    ),
    # Two paragraphs under one heading, then a second heading with the same
    # text: the reference chunk has three non-adjacent spans, so its body
    # exercises the `"\n\n"` gap join — and the third gap is
    # `"\n\n# Multi span\n\n"`, not `"\n\n"`, so a reader that ignored `spans`
    # and sliced `start_char..end_char` would serve the heading line too and
    # fail the committed digest.
    "multispan.md": (
        "# Multi span\n"
        "\n"
        "The release gate names alpha in the first paragraph.\n"
        "\n"
        "The release gate names beta in the second paragraph.\n"
        "\n"
        "# Multi span\n"
        "\n"
        "The release gate names gamma after a repeated heading.\n"
    ),
}

#: `(title, path)` in build order.  The last row duplicates `notes.txt` with
#: the same title, so the contentless build skips it (and writes no second
#: `source_files` row) — the deduplication branch `sag2.py:284-290` shares with
#: the materialised build.
DOCUMENTS = (
    ("Release gate", "guide.md"),
    ("Field notes", "notes.txt"),
    ("Build settings", "config.toml"),
    ("Inner note", "notes/inner.md"),
    ("语料の検索", "語料.txt"),
    ("Astral sample", "astral.md"),
    ("Combining marks", "combining.md"),
    ("CRLF sample", "crlf.md"),
    ("Multi span", "multispan.md"),
    ("Field notes", "notes.txt"),
)

#: At most eight queries.  `q6` matches nothing (an empty hop-0 list is a
#: measured comparison, not a skipped one) and the rest cover Latin, CJK and
#: astral text.
QUERIES = (
    ("q0", "gate"),
    ("q1", "corpus"),
    ("q2", "release gate"),
    ("q3", "nested inner"),
    ("q4", "検索"),
    ("q5", "astral"),
    ("q6", "missingterm"),
    ("q7", "\"byte-exact\""),
)

#: One mutation per source-integrity failure the reader must not serve through.
#: `document` is a path in [`SOURCES`]; `None` marks a probe that mutates a row
#: or the source set instead (spans, the provenance row) and picks its target at
#: runtime.
#:
#: `reference` is the expected class on the reference side, or `None` where the
#: reference does not refuse (Python's slice clamps, inverts or negatively
#: indexes malformed spans); those rows must instead prove the reference served
#: a *different* body, which is the `reference_lossy` record.
PROBES = (
    {
        "name": "byte_change",
        "document": "guide.md",
        "port": "source_changed",
        "reference": "source_changed",
    },
    {
        "name": "file_deleted",
        "document": "notes.txt",
        "port": "source_io",
        "reference": "source_io",
    },
    {
        "name": "file_truncated",
        "document": "notes.txt",
        "port": "source_changed",
        "reference": "source_changed",
    },
    {
        "name": "non_utf8",
        "document": "config.toml",
        "port": "source_not_utf8",
        "reference": "source_not_utf8",
    },
    {
        "name": "spans_out_of_range",
        "document": None,
        "port": "source_spans",
        "reference": None,
    },
    {
        # `[[end, start]]`: Python serves `""`, the port refuses.
        "name": "start_after_end",
        "document": None,
        "port": "source_spans",
        "reference": None,
    },
    {
        # `[[-5, -1]]`: Python indexes from the end and invents a body; the
        # port's `Vec<(u64, u64)>` decode rejects it as `malformed_row`.
        "name": "negative_spans",
        "document": None,
        "port": "malformed_row",
        "reference": None,
    },
    {
        "name": "sha256_tampered",
        "document": "guide.md",
        "port": "source_changed",
        "reference": "source_changed",
    },
    {
        # A `chunks` row whose document has no `source_files` provenance: the
        # reference raises `TypeError` on `None["path"]`, the port refuses with
        # a typed `source_missing`.
        "name": "missing_source_files",
        "document": None,
        "port": "source_missing",
        "reference": "source_missing",
    },
)

PROBE_NAMES = tuple(probe["name"] for probe in PROBES)


# --------------------------------------------------------------------------
# Corpus and golden bytes (pure functions of the constants above)


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def float_bits(value) -> str:
    return struct.pack(">d", float(value)).hex()


def corpus_jsonl() -> bytes:
    """The corpus rows, one canonical JSON object per line.

    The reference reads each row's `sha256` and refuses a mismatch; the port
    ignores that key and reads the file itself.  `text` is empty because a
    contentless build takes the text from the source tree.
    """
    lines = []
    for title, path in DOCUMENTS:
        row = {
            "title": title,
            "text": "",
            "path": path,
            "sha256": sha256(SOURCES[path].encode("utf-8")),
        }
        lines.append(json.dumps(row, ensure_ascii=False, separators=(",", ":")))
    return ("\n".join(lines) + "\n").encode("utf-8")


def queries_tsv() -> bytes:
    return "".join(f"{qid}\t{text}\n" for qid, text in QUERIES).encode("utf-8")


def write_fixture(directory: Path) -> tuple[Path, Path]:
    """Write `corpus.jsonl` and the `sources/` tree; return `(corpus, tree)`."""
    directory.mkdir(parents=True, exist_ok=True)
    tree = directory / "sources"
    for name, text in SOURCES.items():
        path = tree / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    corpus = directory / "corpus.jsonl"
    corpus.write_bytes(corpus_jsonl())
    return corpus, tree


def corpus_rows(corpus: Path) -> list[dict]:
    rows = []
    for line in corpus.read_text(encoding="utf-8").splitlines():
        if line.strip():
            rows.append(json.loads(line))
    return rows


def normalised_signature(raw: str) -> list:
    """`metadata.signature` with its absolute source path blanked.

    The reference resolves `source_dir` and writes the absolute path
    (`sag2.py:215-224`); two builds of the same corpus in different temporary
    directories therefore differ only in that element.
    """
    value = json.loads(raw)
    if not isinstance(value, list):
        return value
    return [value[0], value[1], value[2], "<source>" if value[3] else None, *value[4:]]


# --------------------------------------------------------------------------
# Port side: `sag2-bench` drives the build, the dump and the reader


def run_bench(bench: Path, args: list[str]) -> subprocess.CompletedProcess:
    return subprocess.run([str(bench), *args], capture_output=True, text=True)


def port_build(bench: Path, corpus: Path, output: Path, tree: Path) -> Path:
    """Build the contentless index; return the `r0/index.sqlite` path."""
    completed = run_bench(
        bench,
        [
            "build",
            "--input",
            str(corpus),
            "--output",
            str(output),
            "--repeat",
            "1",
            "--source-dir",
            str(tree),
            "--chunk-chars",
            str(CHUNK_CHARS),
            "--index-workers",
            "1",
            "--format",
            "tsv",
        ],
    )
    index = output / "r0" / "index.sqlite"
    if completed.returncode != 0 or not index.is_file():
        raise HarnessFailure(
            f"the port could not build {corpus}: exit {completed.returncode}: "
            f"{(completed.stderr or completed.stdout).strip()}"
        )
    return index


class HarnessFailure(RuntimeError):
    """The harness cannot proceed (exit 3), as opposed to a divergence."""


def unescape(text: str) -> str:
    result = []
    index = 0
    while index < len(text):
        character = text[index]
        if character != "\\" or index + 1 == len(text):
            result.append(character)
            index += 1
            continue
        following = text[index + 1]
        result.append(
            {"\\": "\\", "t": "\t", "n": "\n", "r": "\r"}.get(following, following)
        )
        index += 2
    return "".join(result)


def parse_dump(text: str, require_source_dir: bool | None = None) -> dict:
    """Parse `sag2-bench dump` into `{qid: {item: [rows]}}` plus the header.

    `require_source_dir` is the replay's mode: `True` demands the `# source_dir`
    header a contentless dump emits, `False` refuses it, `None` ignores it.
    A mismatch means the dump describes a different reader than the replay, so
    it is a harness failure (exit 3), never a row comparison.
    """
    rows: dict[str, dict[str, list[list[str]]]] = {}
    header: dict[str, str] = {}
    for line in text.split("\n"):
        if not line:
            continue
        if line.startswith("#"):
            _, _, rest = line.partition(" ")
            key, _, value = rest.partition(" ")
            header[key] = value
            continue
        fields = line.split("\t")
        if len(fields) < 2:
            raise HarnessFailure(f"dump row is not tab-separated: {line!r}")
        qid = unescape(fields[0])
        item = unescape(fields[1])
        rows.setdefault(qid, {}).setdefault(item, []).append(
            [unescape(field) for field in fields[2:]]
        )
    if require_source_dir is True and "source_dir" not in header:
        raise HarnessFailure(
            "the dump has no `# source_dir` header: a materialised dump is not a "
            "contentless read surface"
        )
    if require_source_dir is False and "source_dir" in header:
        raise HarnessFailure(
            "the dump carries `# source_dir`: a contentless read cannot be compared "
            "as a materialised dump"
        )
    return {"header": header, "queries": rows}


def port_dump(
    bench: Path, index: Path, queries: Path, tree: Path | None
) -> dict:
    args = [
        "dump",
        "--index",
        str(index),
        "--queries",
        str(queries),
        "--limit",
        str(LIMIT),
        "--max-hops",
        str(MAX_HOPS),
    ]
    if tree is not None:
        args += ["--source-dir", str(tree)]
    completed = run_bench(bench, args)
    if completed.returncode != 0:
        raise HarnessFailure(
            f"the port could not dump {index}: exit {completed.returncode}: "
            f"{(completed.stderr or completed.stdout).strip()}"
        )
    return parse_dump(completed.stdout, require_source_dir=tree is not None)


def port_read_surface(
    bench: Path, index: Path, queries: Path, tree: Path, texts: dict[str, str]
) -> dict:
    """The comparable read surface of the port's reader over `index`."""
    dump = port_dump(bench, index, queries, tree)
    surface = {}
    for qid, text in texts.items():
        items = dump["queries"].get(qid, {})
        record = {"query": text, "expression": None, "hop0": [], "chunks": [], "error": None}
        if "expression" in items:
            record["expression"] = items["expression"][0][0] if items["expression"][0] else None
        for row in items.get("hop0", []):
            rank, identifier, document_id, score = row
            record["hop0"].append(
                {
                    "rank": int(rank),
                    "id": int(identifier),
                    "document_id": int(document_id),
                    "score": float_bits(float(score)),
                }
            )
        for row in items.get("hop0.chunk", []):
            (
                rank,
                identifier,
                document_id,
                title,
                heading,
                spans,
                characters,
                source_id,
                content_sha256,
                full_doc,
            ) = row
            record["chunks"].append(
                {
                    "rank": int(rank),
                    "id": int(identifier),
                    "document_id": int(document_id),
                    "title": title,
                    "heading": heading,
                    "spans": spans,
                    "characters": int(characters),
                    "source_id": source_id,
                    "content_sha256": content_sha256,
                    "full_doc": int(full_doc),
                }
            )
        for row in items.get("retrieve.error", []):
            record["error"] = row[0]
        surface[qid] = record
    return surface


# --------------------------------------------------------------------------
# SQL surfaces, shared by both builds


def read_build_surface(db_path: Path) -> dict:
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    db.row_factory = sqlite3.Row
    try:
        chunks = [
            {
                "id": row["id"],
                "document_id": row["document_id"],
                "title": row["title"],
                "heading": row["heading"],
                "start_char": row["start_char"],
                "end_char": row["end_char"],
                "spans": row["spans"],
                "characters": row["characters"],
                "source_id": row["source_id"],
            }
            for row in db.execute(
                "SELECT id,document_id,title,heading,start_char,end_char,spans,characters,"
                "source_id FROM chunks ORDER BY id"
            )
        ]
        source_files = [
            {"document_id": row["document_id"], "path": row["path"], "sha256": row["sha256"]}
            for row in db.execute(
                "SELECT document_id,path,sha256 FROM source_files ORDER BY document_id"
            )
        ]
        documents = db.execute(
            "SELECT COUNT(DISTINCT document_id) FROM chunks"
        ).fetchone()[0]
        chunk_fts = db.execute("SELECT COUNT(*) FROM chunk_fts").fetchone()[0]
        signature = normalised_signature(
            db.execute("SELECT signature FROM metadata").fetchone()[0]
        )
        data = json.loads(
            db.execute("SELECT data FROM index_statistics").fetchone()[0]
        )
    finally:
        db.close()
    return {
        "signature": signature,
        "chunks": chunks,
        "source_files": source_files,
        "documents": documents,
        "chunk_fts": chunk_fts,
        "statistics": {
            "frequencies": data["frequencies"],
            "total": data["total"],
            "document_count": data["document_count"],
            "title_phrases": data["title_phrases"],
            "aliases": data["aliases"],
            "diversity_idf": {
                term: float_bits(value) for term, value in data["diversity_idf"].items()
            },
            "source_statistics_complete": data["source_statistics_complete"],
        },
    }


def original_spans(db_path: Path, chunk_id: int) -> str:
    """The unmutated `chunks.spans` string for `chunk_id`."""
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        row = db.execute("SELECT spans FROM chunks WHERE id = ?", (chunk_id,)).fetchone()
    finally:
        db.close()
    if row is None:
        raise HarnessFailure(f"chunk {chunk_id} has no row in the baseline index")
    return row[0]


def chunk_body(db_path: Path, tree: Path, document_id: int, spans: str) -> str | None:
    """The reference's own `source_content` over a row's spans, or `None`."""
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        row = db.execute(
            "SELECT path FROM source_files WHERE document_id = ?", (document_id,)
        ).fetchone()
    finally:
        db.close()
    if row is None:
        return None
    path = Path(tree) / row[0]
    try:
        text = path.read_bytes().decode("utf-8")
    except (OSError, UnicodeDecodeError):
        return None
    characters = list(text)
    result = ""
    for start, end in json.loads(spans):
        part = "".join(characters[start:end])
        if result and not result.endswith("\n") and not part.startswith("\n"):
            result += "\n\n"
        result += part
    return result


# --------------------------------------------------------------------------
# Mutation battery


def copy_fixture(db_path: Path, tree: Path, target: Path) -> tuple[Path, Path]:
    target.mkdir(parents=True, exist_ok=True)
    copied_db = target / "index.sqlite"
    shutil.copy2(db_path, copied_db)
    copied_tree = target / "sources"
    shutil.copytree(tree, copied_tree)
    return copied_db, copied_tree


def _spans_target(db: sqlite3.Connection, tree: Path) -> tuple[int, int, int] | None:
    """The first chunk whose `end_char` stops before its document does.

    A chunk that reaches the end of its document would produce the same body
    when Python clamps an over-long span, which would make the reference's
    silent acceptance unobservable.  Choosing a proper prefix keeps the two
    bodies distinct.
    """
    for row in db.execute(
        "SELECT id, document_id, start_char, end_char FROM chunks ORDER BY id"
    ):
        identifier, document_id, start, end = row
        source = db.execute(
            "SELECT path FROM source_files WHERE document_id = ?", (document_id,)
        ).fetchone()
        if source is None:
            continue
        try:
            text = (Path(tree) / source[0]).read_bytes().decode("utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        if end < len(text):
            return identifier, int(start), len(text)
    return None


def apply_probe(name: str, db_path: Path, tree: Path) -> dict:
    """Mutate the copied index/source tree and report what was touched.

    Returns `{"document_id": int|None, "chunk_id": int|None}` so the caller can
    assert the mutation is observable in the reads it inspects.
    """
    if name not in PROBE_NAMES:
        raise HarnessFailure(f"unknown probe {name!r}")
    touching = {probe["name"]: probe for probe in PROBES}
    probe = touching[name]
    db = sqlite3.connect(db_path)
    db.row_factory = sqlite3.Row
    try:
        touched = {"document_id": None, "chunk_id": None}
        if name == "missing_source_files":
            row = db.execute(
                "SELECT document_id FROM source_files ORDER BY document_id LIMIT 1"
            ).fetchone()
            if row is None:
                raise HarnessFailure("the fixture has no source_files row to delete")
            db.execute("DELETE FROM source_files WHERE document_id = ?", (row[0],))
            db.commit()
            touched["document_id"] = row[0]
            return touched
        if name in {"spans_out_of_range", "start_after_end", "negative_spans"}:
            if name == "spans_out_of_range":
                target = _spans_target(db, tree)
                if target is None:
                    raise HarnessFailure(
                        "the fixture has no chunk that stops before its document ends"
                    )
                identifier, start, length = target
                spans = [[start, length + 64]]
            else:
                row = db.execute(
                    "SELECT id, document_id, start_char, end_char FROM chunks "
                    "ORDER BY id LIMIT 1"
                ).fetchone()
                if row is None:
                    raise HarnessFailure("the fixture has no chunk row to mutate")
                identifier, document_id, start, end = row
                if end <= start:
                    raise HarnessFailure(f"chunk {identifier} has no positive span")
                # `start > end` and a negative pair: Python clamps/indexes from
                # the end, the port refuses.
                spans = [[end, start]] if name == "start_after_end" else [[-5, -1]]
            db.execute(
                "UPDATE chunks SET spans = ? WHERE id = ?",
                (json.dumps(spans, separators=(",", ":")), identifier),
            )
            db.commit()
            touched["chunk_id"] = identifier
            touched["document_id"] = db.execute(
                "SELECT document_id FROM chunks WHERE id = ?", (identifier,)
            ).fetchone()[0]
            return touched
        document = probe["document"]
        row = db.execute(
            "SELECT document_id FROM source_files WHERE path = ?", (document,)
        ).fetchone()
        if row is None:
            raise HarnessFailure(f"the fixture has no source_files row for {document}")
        touched["document_id"] = row[0]
        path = tree / document
        if name == "byte_change":
            path.write_bytes(path.read_bytes() + b" ")
        elif name == "file_deleted":
            path.unlink()
        elif name == "file_truncated":
            path.write_bytes(path.read_bytes()[:8])
        elif name == "non_utf8":
            data = b"\xff\xfe not utf-8"
            path.write_bytes(data)
            db.execute(
                "UPDATE source_files SET sha256 = ? WHERE path = ?",
                (sha256(data), document),
            )
            db.commit()
        elif name == "sha256_tampered":
            db.execute(
                "UPDATE source_files SET sha256 = ? WHERE path = ?",
                ("0" * 64, document),
            )
            db.commit()
        else:  # pragma: no cover - PROBE_NAMES gates this
            raise HarnessFailure(f"probe {name!r} has no mutation")
        return touched
    finally:
        db.close()


# --------------------------------------------------------------------------
# Reference side (imports the reference implementation lazily)


def reference_imports(scripts: Path):
    import query_reference  # noqa: PLC0415 - reference modules load on demand
    import reference  # noqa: PLC0415

    sag2 = query_reference.import_query_reference(scripts)
    return sag2, reference, query_reference


def reference_build(scripts: Path, corpus: Path, tree: Path, db_path: Path):
    """Build `db_path` with the reference and return `(index, sag2)`."""
    sag2, _, _ = reference_imports(scripts)
    rows = corpus_rows(corpus)
    index = sag2.CorpusIndex(
        db_path,
        rows,
        sha256(corpus.read_bytes()),
        chunk_chars=CHUNK_CHARS,
        index_workers=1,
        source_dir=tree,
    )
    return index


def reference_reader(sag2, db_path: Path, tree: Path):
    """The reference's read-only reader shell (`_retrieve_batch`, `sag2.py:551`).

    The shell skips `CorpusIndex.__init__`, so it neither rebuilds nor
    re-reads statistics: it reads `db_path` with `source_dir` set, exactly the
    object the reference's threaded reader uses for a query.
    """
    reader = sag2.CorpusIndex.__new__(sag2.CorpusIndex)
    reader.db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    reader.db.row_factory = sqlite3.Row
    reader.source_dir = Path(tree).resolve()
    reader._initialize_queries()
    reader._rank_stats = {}
    # No aliases in this corpus; `match_query` then passes the text through.
    reader.name_pattern = None
    reader.aliases = {}
    return reader


def reference_class(identity: dict) -> str:
    """Map one reference exception identity onto the port's error vocabulary."""
    name = identity.get("class", "")
    detail = identity.get("detail", "")
    if name == "ValueError" and detail.startswith("Source changed since indexing"):
        return "source_changed"
    if name in {"FileNotFoundError", "IsADirectoryError", "PermissionError"}:
        return "source_io"
    if name == "UnicodeDecodeError":
        return "source_not_utf8"
    if name == "TypeError" and "slice indices" in detail:
        return "source_spans"
    # `sag2.py:541` subscripts the `None` a missing provenance row yields; the
    # port refuses with `SourceMissing`.  Both mean "no `source_files` row".
    if name == "TypeError" and "not subscriptable" in detail:
        return "source_missing"
    return name.lower() or "error"


def reference_read_surface(
    sag2, reference, query_reference, db_path: Path, tree: Path, texts: dict[str, str]
) -> dict:
    reader = reference_reader(sag2, db_path, tree)
    surface = {}
    try:
        for qid, text in texts.items():
            record = {"query": text, "expression": None, "hop0": [], "chunks": [], "error": None}
            try:
                expression = reader.match_query(text)
                record["expression"] = expression
                hits = reader.retrieve(expression, set(), LIMIT)
            except Exception as error:  # noqa: BLE001 - the reference's own error is the datum
                identity = query_reference.error_identity(error)
                record["error"] = reference_class(identity)
                record["error_detail"] = identity
                surface[qid] = record
                continue
            for rank, hit in enumerate(hits):
                record["hop0"].append(
                    {
                        "rank": rank,
                        "id": hit["id"],
                        "document_id": hit["document_id"],
                        "score": float_bits(hit["score"]),
                    }
                )
                record["chunks"].append(
                    {
                        "rank": rank,
                        "id": hit["id"],
                        "document_id": hit["document_id"],
                        "title": hit["title"],
                        "heading": hit["heading"],
                        "spans": hit["spans"],
                        "characters": hit["characters"],
                        "source_id": hit["source_id"],
                        "content_sha256": sha256(hit["content"].encode("utf-8")),
                        "full_doc": 0 if "full_doc" not in hit else 1,
                    }
                )
            surface[qid] = record
    finally:
        reader.db.close()
    return surface


# --------------------------------------------------------------------------
# Comparison


def first_difference(expected, actual, path: str = "") -> tuple[str, object, object]:
    if type(expected) is not type(actual) and not (
        isinstance(expected, (int, float)) and isinstance(actual, (int, float))
    ):
        return path, expected, actual
    if isinstance(expected, dict):
        for key in expected:
            if key not in actual:
                return f"{path}.{key}", expected[key], "<missing>"
            found = first_difference(expected[key], actual[key], f"{path}.{key}")
            if found[0]:
                return found
        for key in actual:
            if key not in expected:
                return f"{path}.{key}", "<missing>", actual[key]
        return "", None, None
    if isinstance(expected, list):
        if len(expected) != len(actual):
            return f"{path}.length", len(expected), len(actual)
        for index, (left, right) in enumerate(zip(expected, actual)):
            found = first_difference(left, right, f"{path}[{index}]")
            if found[0]:
                return found
        return "", None, None
    if expected != actual:
        return path, expected, actual
    return "", None, None


def compare_surface(expected: dict, actual: dict, prefix: str) -> list[dict]:
    differences = []
    for qid, expected_record in expected.items():
        actual_record = actual.get(qid)
        if actual_record is None:
            differences.append(
                {
                    "item": f"{prefix}.{qid}",
                    "expected": "a record",
                    "actual": "<missing>",
                }
            )
            continue
        where, left, right = first_difference(expected_record, actual_record, prefix + "." + qid)
        if where:
            differences.append({"item": where, "expected": left, "actual": right})
    for qid in actual:
        if qid not in expected:
            differences.append(
                {
                    "item": f"{prefix}.{qid}",
                    "expected": "<missing>",
                    "actual": "a record",
                }
            )
    return differences


def is_empty_read(surface: dict) -> bool:
    return all(
        record["error"] is not None
        or (not record["hop0"] and not record["chunks"])
        for record in surface.values()
    )


def read_coverage(surface: dict) -> dict:
    """Non-vacuity counters for one read surface."""
    return {
        "queries": len(surface),
        "with_hits": sum(1 for record in surface.values() if record["hop0"]),
        "chunks": sum(len(record["chunks"]) for record in surface.values()),
        "errors": sum(1 for record in surface.values() if record["error"]),
    }


def freshness_queries(surface: dict) -> tuple[str, str, int] | None:
    """Two queries whose read surfaces both surface a chunk of one document."""
    by_document: dict[int, list[str]] = {}
    for qid, record in surface.items():
        if record["error"]:
            continue
        for document_id in sorted({chunk["document_id"] for chunk in record["chunks"]}):
            by_document.setdefault(document_id, []).append(qid)
    for document_id in sorted(by_document):
        qids = by_document[document_id]
        if len(qids) >= 2:
            return qids[0], qids[1], document_id
    return None


def freshness_probe(
    bench: Path, db_path: Path, tree: Path, surface: dict, texts: dict[str, str]
) -> list[dict]:
    """Rewrite a source between two queries in **one** `dump` process.

    The reader caches a document per public query, not per handle, so the first
    query serves the original body and the second must re-read, see the changed
    digest and refuse (`source_changed`).  A FIFO is the deterministic way to
    hand the two opens different bytes; it needs a POSIX host (the checker's
    golden is already Linux-only).
    """
    if not hasattr(os, "mkfifo"):
        raise HarnessFailure("the freshness probe needs `os.mkfifo` (POSIX)")
    pair = freshness_queries(surface)
    if pair is None:
        raise HarnessFailure(
            "no two queries surface a chunk of the same document; freshness is unmeasured"
        )
    first, second, document_id = pair
    db = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        row = db.execute(
            "SELECT path FROM source_files WHERE document_id = ?", (document_id,)
        ).fetchone()
    finally:
        db.close()
    if row is None:
        raise HarnessFailure(f"document {document_id} has no source_files row")
    relative = row[0]
    if Path(relative).is_absolute() or ".." in Path(relative).parts:
        raise HarnessFailure(
            f"the freshness document's path {relative!r} escapes the tree"
        )
    target = Path(tempfile.mkdtemp(prefix="sag2-source-freshness-"))
    try:
        copied_db, copied_tree = copy_fixture(db_path, tree, target / "fixture")
        path = copied_tree / relative
        original = path.read_bytes()
        changed = original + b" "
        path.unlink()
        os.mkfifo(path)
        queries = target / "freshness.tsv"
        queries.write_text(
            f"{first}\t{texts[first]}\n{second}\t{texts[second]}\n", encoding="utf-8"
        )
        writer_errors: list[BaseException] = []

        def writer() -> None:
            try:
                for payload in (original, changed):
                    with open(path, "wb") as handle:
                        handle.write(payload)
            except BaseException as error:  # noqa: BLE001 - reported below
                writer_errors.append(error)

        thread = threading.Thread(target=writer, daemon=True)
        thread.start()
        try:
            read = port_read_surface(
                bench,
                copied_db,
                queries,
                copied_tree,
                {first: texts[first], second: texts[second]},
            )
        finally:
            thread.join(timeout=30)
        if writer_errors:
            raise HarnessFailure(f"the freshness writer failed: {writer_errors[0]}")

        divergences: list[dict] = []
        # The body digest the baseline surface recorded for this query/chunk;
        # the first read must reproduce it from the FIFO's original bytes.
        baseline = {
            (qid, chunk["id"]): chunk["content_sha256"]
            for qid, record in surface.items()
            for chunk in record["chunks"]
        }
        served = [
            chunk
            for chunk in read.get(first, {}).get("chunks", [])
            if chunk["document_id"] == document_id
        ]
        if not served:
            divergences.append(
                {
                    "item": "freshness.first-query",
                    "expected": "a chunk of the document",
                    "actual": "none",
                }
            )
        elif any(
            baseline.get((first, chunk["id"])) != chunk["content_sha256"]
            for chunk in served
        ):
            divergences.append(
                {
                    "item": "freshness.first-query-body",
                    "expected": "the baseline body digest",
                    "actual": "another digest",
                }
            )
        second_record = read.get(second, {})
        if second_record.get("error") != "source_changed":
            divergences.append(
                {
                    "item": "freshness.second-query",
                    "expected": "source_changed",
                    "actual": second_record.get("error") or "no error",
                }
            )
        if any(
            chunk["document_id"] == document_id
            for chunk in second_record.get("chunks", [])
        ):
            divergences.append(
                {
                    "item": "freshness.second-query-served",
                    "expected": "no chunk from the changed document",
                    "actual": "a chunk",
                }
            )
        return divergences
    finally:
        shutil.rmtree(target, ignore_errors=True)


# --------------------------------------------------------------------------
# Golden export


def write_json(path: Path, value) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf-8",
    )


def describe(root: Path, path: Path, data: bytes) -> dict:
    relative = path.relative_to(root).as_posix()
    return {"path": relative, "bytes": len(data), "sha256": sha256(data)}


def reference_environment(scripts: Path) -> dict:
    import platform  # noqa: PLC0415 - only the exporter needs it
    import unicodedata  # noqa: PLC0415

    return {
        "python": platform.python_version(),
        "unicode": unicodedata.unidata_version,
        "sqlite": sqlite3.sqlite_version,
        "reference": {
            "sag2_py_sha256": sha256((scripts / "sag2.py").read_bytes()),
            "chunking_py_sha256": sha256((scripts / "chunking.py").read_bytes()),
        },
    }


def export_golden(golden: Path, scripts: Path, bench: Path) -> int:
    if not scripts.joinpath("sag2.py").is_file():
        raise HarnessFailure(f"{scripts} does not hold the reference sag2.py")
    if not bench.is_file():
        raise HarnessFailure(f"{bench} is missing; build it with `cargo build -p sag2-bench`")
    if golden.exists():
        shutil.rmtree(golden)
    golden.mkdir(parents=True)
    corpus, tree = write_fixture(golden)
    queries = golden / "queries.tsv"
    queries.write_bytes(queries_tsv())

    sag2, reference_module, query_reference = reference_imports(scripts)
    with tempfile.TemporaryDirectory(prefix="sag2-source-golden-") as scratch:
        scratch_path = Path(scratch)
        reference_db = scratch_path / "reference.sqlite"
        index = reference_build(scripts, corpus, tree, reference_db)
        try:
            build = read_build_surface(reference_db)
            texts = {qid: text for qid, text in QUERIES}
            read = reference_read_surface(
                sag2, reference_module, query_reference, reference_db, tree, texts
            )
        finally:
            index.close()
        if is_empty_read(read):
            raise HarnessFailure("the exported golden's read surface is empty")
        write_json(golden / "reference" / "build.json", build)
        write_json(golden / "reference" / "read.json", read)

        # The port must reproduce the same rows before the golden is written:
        # a golden is a checked observation, never a guess.
        port_db = port_build(bench, corpus, scratch_path / "port-out", tree)
        port_build_rows = read_build_surface(port_db)
        differences = compare_surface(
            {"build": build}, {"build": port_build_rows}, "export.build"
        )
        port_read = port_read_surface(
            bench, port_db, queries, tree, {qid: text for qid, text in QUERIES}
        )
        differences += compare_surface(read, port_read, "export.read")
        if differences:
            first = differences[0]
            raise HarnessFailure(
                "the port does not reproduce the reference rows: "
                f"{first['item']} expected={first['expected']!r} port={first['actual']!r} "
                f"({len(differences)} difference(s))"
            )

    payloads = {}
    for path in sorted(golden.rglob("*")):
        if path.is_file() and path.name != "manifest.json":
            payloads[path.relative_to(golden).as_posix()] = path.read_bytes()
    files = [describe(golden, golden / name, data) for name, data in sorted(payloads.items())]
    manifest = {
        "format": FORMAT,
        "corpus_fingerprint": sha256(corpus_jsonl()),
        "corpus_documents": len(DOCUMENTS),
        "corpus_bytes": len(corpus_jsonl()),
        "chunk_chars": CHUNK_CHARS,
        "selectors": {
            "limit": LIMIT,
            "max_hops": MAX_HOPS,
            "queries": [qid for qid, _ in QUERIES],
            "probes": list(PROBE_NAMES),
            "index_workers": 1,
        },
        "environment": reference_environment(scripts),
        "probes": [
            {
                "name": probe["name"],
                "port": probe["port"],
                "reference": probe["reference"],
            }
            for probe in PROBES
        ],
        "files": files,
    }
    manifest["selectors_sha256"] = sha256(
        json.dumps(manifest["selectors"], sort_keys=True, separators=(",", ":")).encode()
    )
    write_json(golden / "manifest.json", manifest)
    total = sum(entry["bytes"] for entry in files) + (golden / "manifest.json").stat().st_size
    print(
        f"source-golden: wrote {len(files)} files, {total} bytes to {golden} "
        f"({len(DOCUMENTS)} documents, {len(QUERIES)} queries, {len(PROBES)} probes)"
    )
    return EXIT_OK


# --------------------------------------------------------------------------
# Differential run


def differential(
    scripts: Path, bench: Path, out: Path, keep: bool
) -> int:
    if not scripts.joinpath("sag2.py").is_file():
        raise HarnessFailure(f"{scripts} does not hold the reference sag2.py")
    if not bench.is_file():
        raise HarnessFailure(f"{bench} is missing; build it with `cargo build -p sag2-bench`")
    out.mkdir(parents=True, exist_ok=True)
    fixture = out / "fixture"
    if fixture.exists():
        shutil.rmtree(fixture)
    corpus, tree = write_fixture(fixture)
    queries = fixture / "queries.tsv"
    queries.write_bytes(queries_tsv())

    # The absolute-path row is a differential-only document: it proves the
    # corpus path may override `source_dir`, and it cannot live in the golden
    # because its path is a temporary directory.
    absolute_root = fixture / "absolute"
    absolute_root.mkdir()
    absolute_file = absolute_root / "absolute.md"
    absolute_file.write_text("# Absolute\n\nAn absolute row path overrides the tree.\n", encoding="utf-8")
    rows = corpus_rows(corpus)
    rows.append(
        {
            "title": "Absolute row",
            "text": "",
            "path": str(absolute_file),
            "sha256": sha256(absolute_file.read_bytes()),
        }
    )
    dependency_corpus = fixture / "corpus-absolute.jsonl"
    dependency_corpus.write_text(
        "".join(
            json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n" for row in rows
        ),
        encoding="utf-8",
    )

    texts = {qid: text for qid, text in QUERIES}
    texts["q8"] = "absolute"
    dependency_queries = fixture / "queries-absolute.tsv"
    dependency_queries.write_text(
        "".join(f"{qid}\t{text}\n" for qid, text in texts.items()), encoding="utf-8"
    )

    divergences: list[dict] = []
    sag2, reference_module, query_reference = reference_imports(scripts)

    # 1. Reference builds + the reference reads its own DB.
    reference_db = fixture / "reference.sqlite"
    index = reference_build(scripts, dependency_corpus, tree, reference_db)
    index.close()
    reference_build_rows = read_build_surface(reference_db)
    reference_read = reference_read_surface(
        sag2, reference_module, query_reference, reference_db, tree, texts
    )

    # 2. The port reads the reference's DB (`--source-dir`).
    port_from_reference = port_read_surface(bench, reference_db, dependency_queries, tree, texts)
    divergences += compare_surface(reference_read, port_from_reference, "read.reference-db")

    # 3. The port builds the same corpus; its rows must match the reference's.
    port_db = port_build(bench, dependency_corpus, fixture / "port-out", tree)
    port_build_rows = read_build_surface(port_db)
    divergences += compare_surface(
        {"build": reference_build_rows}, {"build": port_build_rows}, "build"
    )

    # 4. The reference reads the port's DB; its rows must match too.
    reference_from_port = reference_read_surface(
        sag2, reference_module, query_reference, port_db, tree, texts
    )
    divergences += compare_surface(
        reference_read, reference_from_port, "read.port-db"
    )

    # 5. Mutation battery: both sides must refuse (see `PROBES`).
    probes = []
    for probe in PROBES:
        name = probe["name"]
        target = fixture / "probes" / name
        copied_db, copied_tree = copy_fixture(reference_db, tree, target)
        touched = apply_probe(name, copied_db, copied_tree)
        entries = {"name": name, "reference": None, "port": None, "lossy": None}
        mutated_chunk = touched["chunk_id"]
        mutated_document = touched["document_id"]
        # The reference side.
        reference_error = None
        try:
            reader = reference_reader(sag2, copied_db, copied_tree)
            try:
                for qid, text in texts.items():
                    expression = reader.match_query(text)
                    hits = reader.retrieve(expression, set(), LIMIT)
                    for hit in hits:
                        if mutated_chunk is not None:
                            if hit["id"] != mutated_chunk or probe["reference"] is not None:
                                # Other chunks of the mutated document are
                                # unaffected when only one row's spans moved.
                                continue
                            # The documented Python clamp: record the body it
                            # served so the difference from the row's own
                            # content is observable.
                            baseline = chunk_body(
                                reference_db,
                                tree,
                                hit["document_id"],
                                original_spans(reference_db, mutated_chunk),
                            )
                            entries["lossy"] = {
                                "query": qid,
                                "id": hit["id"],
                                "content_sha256": sha256(hit["content"].encode("utf-8")),
                                "differs": hit["content"] != baseline,
                            }
                        elif (
                            mutated_document is not None
                            and hit["document_id"] == mutated_document
                        ):
                            entries["reference"] = "served a mutated document"
            finally:
                reader.db.close()
        except Exception as error:  # noqa: BLE001 - the reference's error is the datum
            identity = query_reference.error_identity(error)
            reference_error = reference_class(identity)
            entries["reference"] = reference_error
            entries["reference_detail"] = identity["detail"]
        # The port side reads the same copied DB and tree.
        port_surface = port_read_surface(bench, copied_db, dependency_queries, copied_tree, texts)
        port_errors = sorted(
            {record["error"] for record in port_surface.values() if record["error"]}
        )
        served = [
            chunk
            for record in port_surface.values()
            for chunk in record["chunks"]
            if (touched["chunk_id"] is not None and chunk["id"] == touched["chunk_id"])
            or (
                touched["document_id"] is not None
                and chunk["document_id"] == touched["document_id"]
            )
        ]
        entries["port"] = probe["port"] if probe["port"] in port_errors else (port_errors or None)
        entries["port_errors"] = port_errors
        entries["port_served_mutated"] = len(served)
        if probe["reference"] is not None:
            if entries["reference"] != probe["reference"]:
                divergences.append(
                    {
                        "item": f"probe.{name}.reference",
                        "expected": probe["reference"],
                        "actual": entries["reference"],
                    }
                )
        else:
            if entries["reference"] is not None:
                divergences.append(
                    {
                        "item": f"probe.{name}.reference",
                        "expected": "no exception, a silently different body",
                        "actual": entries["reference"],
                    }
                )
            elif not (entries["lossy"] and entries["lossy"]["differs"]):
                divergences.append(
                    {
                        "item": f"probe.{name}.reference-lossy",
                        "expected": "the clamped body differs from the row's content",
                        "actual": entries["lossy"],
                    }
                )
        if probe["port"] not in port_errors:
            divergences.append(
                {
                    "item": f"probe.{name}.port",
                    "expected": probe["port"],
                    "actual": port_errors or "no error",
                }
            )
        if served:
            divergences.append(
                {
                    "item": f"probe.{name}.port-served",
                    "expected": "no chunk from the mutated source",
                    "actual": f"{len(served)} chunk(s)",
                }
            )
        probes.append(entries)

    # 5b. Freshness: one `dump` process, two queries, the file rewritten between
    # them.  The fixture's absolute-path row is excluded because it deliberately
    # names a file outside the tree.
    relative_texts = {qid: text for qid, text in QUERIES}
    relative_read = {
        qid: record for qid, record in reference_read.items() if qid in relative_texts
    }
    divergences += freshness_probe(
        bench, reference_db, tree, relative_read, relative_texts
    )

    # 6. Non-vacuity: the read surfaces and the build surface must hold content.
    coverage = read_coverage(reference_read)
    if not coverage["with_hits"] or not coverage["chunks"]:
        raise HarnessFailure(f"the read comparison is vacuous: {coverage}")
    if coverage["errors"]:
        raise HarnessFailure(f"the baseline reference read already errors: {coverage}")
    if not any(not record["hop0"] for record in reference_read.values()):
        raise HarnessFailure("no query returns an empty hop-0 list; emptiness is unmeasured")
    if not reference_build_rows["source_files"]:
        raise HarnessFailure("the reference build wrote no source_files rows")
    if len(reference_build_rows["chunks"]) <= len(DOCUMENTS):
        raise HarnessFailure("the fixture does not produce several chunks per document")

    write_json(
        out / "summary.json",
        {
            "build": {"reference": reference_build_rows, "port": port_build_rows},
            "read": {"reference": reference_read, "port": port_from_reference},
            "probes": probes,
            "coverage": coverage,
            "divergences": divergences,
        },
    )
    print(
        f"build: {len(reference_build_rows['chunks'])} chunks, "
        f"{len(reference_build_rows['source_files'])} source_files rows, "
        f"{reference_build_rows['documents']} documents, "
        f"{reference_build_rows['chunk_fts']} chunk_fts rows"
    )
    print(
        f"read: {coverage['queries']} queries, {coverage['with_hits']} with hits, "
        f"{coverage['chunks']} materialised chunks"
    )
    for entry in probes:
        print(
            f"probe {entry['name']:<20} reference={entry['reference']!s:<16} "
            f"port={', '.join(entry['port_errors']) or 'none'}"
        )
    for divergence in divergences:
        print(
            f"DIVERGENCE {divergence['item']}: expected={divergence['expected']!r} "
            f"actual={divergence['actual']!r}"
        )
    if divergences:
        print(f"source-dir: FAIL - {len(divergences)} divergence(s)")
        return EXIT_DIVERGENCE
    print("source-dir: OK - 0 divergences; every probe caught on both sides")
    if not keep:
        shutil.rmtree(out, ignore_errors=True)
    return EXIT_OK


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--reference", type=Path, default=DEFAULT_REFERENCE)
    parser.add_argument("--bench", type=Path, default=DEFAULT_BENCH)
    parser.add_argument("--out", type=Path, default=DEFAULT_OUT)
    parser.add_argument("--keep", action="store_true", help="keep the fixture directories")
    parser.add_argument(
        "--export-golden",
        type=Path,
        default=None,
        help="write the reference rows and manifest to this directory",
    )
    args = parser.parse_args(argv)
    try:
        if args.export_golden is not None:
            return export_golden(args.export_golden, args.reference, args.bench)
        return differential(args.reference, args.bench, args.out, args.keep)
    except HarnessFailure as error:
        print(f"source-dir: HARNESS: {error}", file=sys.stderr)
        return EXIT_HARNESS
    except (OSError, sqlite3.Error, KeyError, TypeError, ValueError) as error:
        print(
            f"source-dir: HARNESS: {type(error).__name__}: {error}",
            file=sys.stderr,
        )
        return EXIT_HARNESS


if __name__ == "__main__":
    raise SystemExit(main())
