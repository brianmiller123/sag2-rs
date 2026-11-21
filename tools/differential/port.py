"""Port side: drive `sag2-cli` and dump the index it builds.

`build` and every `match_query` expression go through the shipped CLI, so the
comparison exercises the same entry points a user runs.  `search` prints the
expression before retrieval, which is why a non-zero exit (a malformed FTS5
expression for a legal query) still yields the comparable line.
"""

from __future__ import annotations

import json
import sqlite3
import struct
import subprocess
from pathlib import Path

CHUNK_COLUMNS = (
    "id",
    "document_id",
    "title",
    "heading",
    "content",
    "full_doc",
    "spans",
    "characters",
    "source_id",
)
EXPRESSION_PREFIX = "expression: "

# `sag2-cli` exit codes (`main.rs`): 0 success, 2 gate comparison failure
# (`verify` only), 3 usage/open/build failure — the documented rejection.
# 101 is Rust's panic exit: a crash is never a rejection.
REJECTION_EXIT = 3
PANIC_EXIT = 101


def run_build(
    cli: Path, corpus: Path, index: Path, index_workers: int | None = None
) -> subprocess.CompletedProcess:
    command = [str(cli), "build", "--input", str(corpus), "--output", str(index)]
    if index_workers is not None:
        command.extend(["--index-workers", str(index_workers)])
    return subprocess.run(command, capture_output=True, text=True)


def expression(cli: Path, index: Path, query: str) -> dict:
    """`CorpusIndex.match_query`'s expression, as the CLI prints it."""
    completed = subprocess.run(
        [str(cli), "search", "--index", str(index), "--query", query],
        capture_output=True,
        text=True,
    )
    for line in completed.stdout.splitlines():
        if line.startswith(EXPRESSION_PREFIX):
            return {"expression": line[len(EXPRESSION_PREFIX) :]}
    return {
        "error": f"{completed.returncode}: {(completed.stderr or completed.stdout).strip()}",
        "returncode": completed.returncode,
    }


def float_bits(value) -> str:
    return struct.pack(">d", float(value)).hex()


def chunk_rows(index: Path) -> list[dict]:
    """Chunk rows, or an empty list when the build never reached the insert."""
    db = sqlite3.connect(f"file:{index}?mode=ro", uri=True)
    db.row_factory = sqlite3.Row
    try:
        present = db.execute(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='chunks')"
        ).fetchone()[0]
        if not present:
            return []
        return [
            {column: row[column] for column in CHUNK_COLUMNS}
            for row in db.execute(
                f"SELECT {','.join(CHUNK_COLUMNS)} FROM chunks ORDER BY id"
            )
        ]
    finally:
        db.close()


def dump(cli: Path, index: Path, queries) -> dict:
    db = sqlite3.connect(f"file:{index}?mode=ro", uri=True)
    db.row_factory = sqlite3.Row
    try:
        chunks = [
            {column: row[column] for column in CHUNK_COLUMNS}
            for row in db.execute(
                f"SELECT {','.join(CHUNK_COLUMNS)} FROM chunks ORDER BY id"
            )
        ]
        raw = db.execute("SELECT data FROM index_statistics").fetchone()[0]
        data = json.loads(raw)
        signature = db.execute("SELECT signature FROM metadata").fetchone()[0]
        documents = db.execute("SELECT COUNT(DISTINCT document_id) FROM chunks").fetchone()[0]
    finally:
        db.close()
    return {
        "signature": signature,
        "chunks": chunks,
        "documents": documents,
        "freq_keys": len(data["frequencies"]),
        "statistics": {
            "frequencies": data["frequencies"],
            "total": data["total"],
            "document_count": data["document_count"],
            "title_phrases": data["title_phrases"],
            "aliases": data["aliases"],
            "diversity_idf": {term: float_bits(value) for term, value in data["diversity_idf"].items()},
            "source_statistics_complete": data["source_statistics_complete"],
            "raw": raw,
        },
        "match_query": {query: expression(cli, index, query) for query in queries},
    }
