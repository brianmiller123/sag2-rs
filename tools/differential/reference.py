"""Reference side: build an index with the Python `sag2.py` and dump it.

The reference checkout is imported read-only.  `pyuca` and `tiktoken` are
absent on this machine and unused by everything compared here (the build, the
cached statistics and `match_query`), so they are stubbed in `sys.modules`;
`load_rank_extension` is stubbed because ranking is not compared and the C
extension is compiled on first use.  `hashlib.file_digest` (3.11+) is
backported on an older interpreter, because `sag2.py:1048` calls it.  Bytecode
is kept out of the checkout.
"""

from __future__ import annotations

import hashlib
import json
import platform
import sqlite3
import struct
import sys
import tempfile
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


def prepare_import() -> None:
    """Keep bytecode and caches out of the read-only reference checkout."""
    sys.dont_write_bytecode = True
    if sys.pycache_prefix is None:
        sys.pycache_prefix = str(Path(tempfile.gettempdir()) / "sag2-differential-pyc")


def file_digest(fileobj, digest, /, *, _bufsize=2**18):
    """CPython's `hashlib.file_digest`, verbatim in algorithm (3.12.3).

    Transcribed from ``Lib/hashlib.py`` of CPython 3.12.3 (this host's
    ``/usr/lib/python3.12/hashlib.py``; the function was added in 3.11).
    ``digest`` is an algorithm name or a callable that returns a hash object;
    a ``BytesIO`` is hashed from its buffer; any other file object must be
    open for binary reading and is read in ``2**18``-byte chunks into one
    preallocated buffer.  Returns the digest object.
    """
    if isinstance(digest, str):
        digestobj = hashlib.new(digest)
    else:
        digestobj = digest()

    if hasattr(fileobj, "getbuffer"):
        # io.BytesIO object, use zero-copy buffer
        digestobj.update(fileobj.getbuffer())
        return digestobj

    # Only binary files implement readinto().
    if not (
        hasattr(fileobj, "readinto")
        and hasattr(fileobj, "readable")
        and fileobj.readable()
    ):
        raise ValueError(
            f"'{fileobj!r}' is not a file-like object in binary reading mode."
        )

    # binary file, socket.SocketIO object
    # Note: socket I/O uses different syscalls than file I/O.
    buf = bytearray(_bufsize)  # Reusable buffer to reduce allocations.
    view = memoryview(buf)
    while True:
        size = fileobj.readinto(buf)
        if size == 0:
            break  # EOF
        digestobj.update(view[:size])

    return digestobj


def backport_file_digest() -> bool:
    """Define ``hashlib.file_digest`` when the interpreter lacks it; say whether it did.

    ``sag2.py:1048`` (``corpus_fingerprint``) calls it and the reference declares
    ``requires-python = ">=3.11"``, while this harness pins 3.10.18 for its
    Unicode tables.  An interpreter that has the function keeps its own.
    """
    if hasattr(hashlib, "file_digest"):
        return False
    hashlib.file_digest = file_digest
    return True

#: Starts the line `import_reference` prints about the environment it made.
ENVIRONMENT_PREFIX = "reference environment: "


def import_reference(scripts: Path):
    """Import `sag2` from `scripts` with the unused third-party modules stubbed.

    At a process's first import, prints the environment line - the
    interpreter, the backport, the stubs - so every harness that gets them
    records them once, and a run is never mistaken for a native 3.11 one.
    """
    first_import = "sag2" not in sys.modules
    prepare_import()
    backport_file_digest()
    if str(scripts) not in sys.path:
        sys.path.insert(0, str(scripts))
    if "tiktoken" not in sys.modules:
        tiktoken = type(sys)("tiktoken")
        tiktoken.get_encoding = lambda name: None
        sys.modules["tiktoken"] = tiktoken
    if "pyuca" not in sys.modules:
        pyuca = type(sys)("pyuca")

        class Collator:
            UCA_VERSION = "9.0.0"
            # The query driver reports whether the real pyuca was available;
            # this marker is what distinguishes the stub from it.
            SAG2_STUB = True

            def sort_key(self, text):
                return tuple(ord(character) for character in text)

        pyuca.Collator = Collator
        sys.modules["pyuca"] = pyuca
    if first_import:
        notes = [f"python {platform.python_version()}"]
        if hashlib.file_digest is file_digest:
            notes.append("hashlib.file_digest backported by the harness")
        notes.append("tiktoken and pyuca stubbed by the harness")
        print(ENVIRONMENT_PREFIX + "; ".join(notes))
    import sag2

    # Ranking is not compared; the FTS5 extension would be compiled on first
    # use (`sag2_rank.py`).  `match_query` never reaches it.
    sag2.load_rank_extension = lambda connection: None
    return sag2


def fingerprint(corpus_bytes: bytes) -> str:
    return hashlib.sha256(corpus_bytes).hexdigest()


def float_bits(value) -> str:
    return struct.pack(">d", float(value)).hex()


def dump(db: sqlite3.Connection, match_query) -> dict:
    """The comparable reference surface of one built index."""
    db.row_factory = sqlite3.Row
    chunks = [
        {column: row[column] for column in CHUNK_COLUMNS}
        for row in db.execute(
            f"SELECT {','.join(CHUNK_COLUMNS)} FROM chunks ORDER BY id"
        )
    ]
    raw = db.execute("SELECT data FROM index_statistics").fetchone()[0]
    data = json.loads(raw)
    return {
        "signature": db.execute("SELECT signature FROM metadata").fetchone()[0],
        "chunks": chunks,
        "documents": db.execute("SELECT COUNT(DISTINCT document_id) FROM chunks").fetchone()[0],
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
        "match_query": match_query,
    }


def build(sag2, corpus_rows: list[dict], corpus_bytes: bytes, db_path: Path, queries):
    """Build `db_path` and return `(dump, None)` or `(None, error text)`."""
    try:
        index = sag2.CorpusIndex(db_path, corpus_rows, fingerprint(corpus_bytes))
    except Exception as error:  # noqa: BLE001 - the reference's own error is the datum
        return None, f"{type(error).__name__}: {error}"
    expressions = {}
    for query in queries:
        try:
            expressions[query] = {"expression": index.match_query(query)}
        except Exception as error:  # noqa: BLE001 - recorded, not emulated
            expressions[query] = {"error": f"{type(error).__name__}: {error}"}
    try:
        surface = dump(index.db, expressions)
    finally:
        index.close()
    return surface, None
