#!/usr/bin/env python3
"""Regenerate `tools/differential/golden/` from the Python reference.

Developer-only: this is the one place that imports the reference (`sag2.py`,
`native/sag_rank.c`) and records what it produced.  CI never runs it; CI runs
`ci_check.py`, which only compares the committed golden with a freshly built
index.

The output is a pure function of this file plus the reference checkout: the
corpus, the query set and every serialisation are deterministic, and
`PYTHONHASHSEED=0` is pinned before the reference is imported because its
`diversity_idf` stream is set-derived.  Running the script twice on the same
checkout therefore writes byte-identical files, and `ci_check.py` refuses a
golden whose sha256 no longer matches its manifest.

Usage:

    python3 tools/differential/export_golden.py
    python3 tools/differential/export_golden.py --reference ../SAG-Benchmark/sag2/scripts
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import sqlite3
import sys
import tempfile
import unicodedata
from pathlib import Path

if os.environ.get("PYTHONHASHSEED") != "0":
    # `_load_statistics` builds `diversity_idf` from a `set`-derived stream;
    # the reference dump is only byte-stable with a fixed hash seed.
    os.execve(sys.executable, [sys.executable, *sys.argv], {**os.environ, "PYTHONHASHSEED": "0"})

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]
DEFAULT_REFERENCE = REPO_ROOT.parent / "SAG-Benchmark" / "sag2" / "scripts"
DEFAULT_GOLDEN = HERE / "golden"

# The port parameter the CI job pins.  Index bytes are worker-count independent
# (Gate B's worker cases), but a fixed count keeps the manifest a complete
# description of the comparison.
INDEX_WORKERS = 4

# `sag2-bench dump` reads its expansion parameters from the port's defaults;
# the reference side is read from `search_sag2`'s signature at regeneration
# time, so a reference default change makes the exported records and the header
# disagree instead of silently exercising another limit.
QUERY_MAX_HOPS = 1
QUERY_LIMITS = (100, 1)
JUDGE_MAX_HOPS = (0, 1, 2)

# The judge stage's pinned configuration: the existing harness's non-default
# set (`run.py` `JUDGE_CONFIGS`).  `candidate_k 7` keeps the final head below
# the ten-candidate DPP cap so the head slice is the whole result, `seed_k 3`
# narrows the carried frontier and `expansion_term_limit 5` the expansion list.
# It exercises pool carry, the hop-2 evidence attach and the head slice while
# keeping the committed artifact small; `ci_check.py` passes these values to
# `search-dump` explicitly, so the port's own defaults are never assumed.
JUDGE_CONFIG = {"candidate_k": 7, "seed_k": 3, "expansion_term_limit": 5}

# Every shape B2-n / Q-1 / Q-2 caught a real bug with, except empty title/text:
# both builds reject those rows (`sag2.py:286-290`, `BuildError::EmptyDocument`),
# so they cannot live in a corpus that must build.  They are carried by the
# documented-rejection probes below instead.
CORPUS_ROWS = [
    # pure CJK
    {"title": "纯中文标题", "text": "内存安全。所有权模型。借用检查器在编译期完成检查。并发线程锁事务索引检索文档句子语义向量排序。"},
    # CJK + Latin
    {
        "title": "CJK + Latin 混排",
        "text": "Rust 的所有权模型保证内存安全。Borrow checker 在编译期工作。\n"
        "第二段 mixing 中英文 words 与标点！Third sentence ends here.",
    },
    # astral plane
    {
        "title": "Astral 😀 𝐀𝐁𝐂 𐐀",
        "text": "emoji 😀🚀🧬 and math 𝐀𝐁𝐂𝕏 and Deseret 𐐀 plus ✈️ variation selector.",
    },
    # combining marks, decomposed + precomposed, Hangul jamo/syllable
    {
        "title": "Combining e\u0301",
        "text": "precomposed é vs e\u0301; standalone \u0301 at the start; "
        "a\u0308 n\u0303 o\u0328; Hangul jamo \u1100\u1161\u11a8 and syllable 각.",
    },
    # markdown, .md
    {
        "title": "Markdown 文档",
        "text": "---\ntitle: front\n---\n\n# 主标题\n\n段落 one.\n\n## 子标题 ##\n\n"
        "- item a\n- item b\n\n```rust\nfn main() {}\n```\n\n### 三级\n\n尾段 with `code`.",
        "path": "notes.md",
    },
    # nested .markdown
    {
        "title": "Nested MD dir",
        "text": "# A\n\nbody A.\n\n## B\n\nbody B.\n\n### C\n\nbody C.",
        "path": "docs/deep/path.markdown",
    },
    # upper-case .MD (suffix matching is case-insensitive)
    {"title": "Upper MD", "text": "# Upper heading\n\nbody.", "path": "UPPER.MD"},
    # empty path: falsy in Python, so the reference falls back to Markdown
    {
        "title": "Empty path markdown-shaped",
        "text": "# Heading one\n\nbody text here.\n\n## Sub\n\nmore body.",
        "path": "",
    },
    # JSON null idx
    {"title": "Null idx markdown-shaped", "text": "# Heading one\n\nbody text here.", "idx": None},
    # absent path/idx
    {"title": "Absent path markdown-shaped", "text": "# Heading one\n\nbody text here."},
    # trailing slash: `PurePath("x.md/").name == "x.md"`, so Markdown is taken
    {
        "title": "Trailing slash md",
        "text": "# Heading one\n\nbody text here.\n\n## Sub\n\nmore body.",
        "path": "x.md/",
    },
    # trailing `/.` segment collapses the same way
    {"title": "Trailing dot segment md", "text": "# Collapsed heading\n\ncollapsed body.", "path": "x.md/."},
    # trailing slash on a dotfile: no suffix, plain text
    {"title": "Trailing slash dotfile", "text": "# not a heading\n\nplain text.", "path": ".md/"},
    # over-long single line
    {"title": "无路径 long line", "text": "x" * 3000},
    # CRLF line endings
    {"title": "CRLF doc", "text": "first line.\r\nsecond line!\r\nthird?"},
    # duplicate documents, exact bytes
    {"title": "Duplicated", "text": "same body text"},
    {"title": "Duplicated", "text": "same body text"},
    # alias/folding anchors for `statistics.aliases` and `repair_names`
    {"title": "Café", "text": "coffee house."},
    {"title": "München", "text": "Bavarian capital."},
    {"title": "Zürich", "text": "Swiss city."},
    {"title": "ZURICH", "text": "Swiss city uppercase."},
    {"title": "İstanbul", "text": "city on the Bosphorus."},
    # empty-string idx (a third idx shape next to null/absent)
    {"title": "Idx empty", "text": "empty idx string", "idx": ""},
    # heading + sentence overlap so expansion terms and interleave are non-empty
    {
        "title": "Overlap doc",
        "text": "# Overlap heading\n\n" + ("句子 overlap. " * 120),
        "path": "overlap.md",
    },
]

# The query shapes B2-n / Q-1 / Q-2 named: quote, NEAR, `*`, CJK, combining
# marks, mixed case, the 80-term cap and the empty expression.  The whole set
# feeds the build stage's `match_query` comparison.
QUERIES = [
    "内存 安全 所有权 借用",
    "Rust ownership borrow checker",
    "München Zürich",
    '"quoted phrase"',
    "Rust NEAR/3 ownership",
    "phrase* *wild",
    "MÜNCHEN münchen",
    "e\u0301 é",
    "Rust ownership " + " ".join(f"tok{index}" for index in range(100)),
    "",
    "İstanbul",
    "Café Ångström Straße",
]

# The result stages (`dump` / `search-dump`) replay only the queries both sides
# evaluate cleanly.  The quote, `NEAR` and `*` shapes are expression-level
# checks: the reference's `retrieve_expansion` builds a malformed FTS5 `OR`
# expression for them and raises (the build-stage `match_query` comparison
# still covers their expressions).  The combining/alias queries are excluded
# from the *query* stage because their expansion terms tie on score, and the
# reference's absent `pyuca` orders ties by code point; the judge stage accepts
# that tie as `judge.reference_collation` by comparing term records per term,
# but `query.term.meta` is an ordered list and would report the substitution as
# a port divergence.  Both shapes remain in `queries.tsv` and the build stage.
RESULT_QIDS = ("q0", "q1", "q2", "q6", "q8", "q9", "q10")

# The rows both implementations must reject on the documented path.  The
# reference raises `ValueError("Corpus row N needs non-empty title and text")`;
# the port exits 3 with `BuildError::EmptyDocument` and writes no chunks table.
REJECTIONS = [
    {"name": "empty-title", "row": {"title": "", "text": "body"}},
    {"name": "whitespace-title", "row": {"title": " \t\u001c\u00a0", "text": "body"}},
    {"name": "empty-text", "row": {"title": "title", "text": ""}},
    {"name": "whitespace-text", "row": {"title": "title", "text": " \n\t\u001c\u00a0"}},
]
REJECTION_MESSAGE = "needs non-empty title and text"

# The manifest's `format`; `ci_check.py` refuses an unknown one.
FORMAT = 1


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def json_text(value) -> str:
    """Canonical indented JSON (the manifest): sorted keys, one trailing newline."""
    return json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True) + "\n"


def json_compact(value) -> str:
    """Canonical compact JSON (the reference dumps).

    Sorted keys and no insignificant whitespace: the reference surfaces are
    large, and the golden's size budget matters more than literal line diffs.
    `ci_check.py` names every differing item, and `jq` renders a dump for
    inspection.
    """
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n"


def write(root: Path, path: Path, data: bytes) -> dict:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return {"path": path.relative_to(root).as_posix(), "bytes": len(data), "sha256": sha256(data)}


def labelled() -> list[tuple[str, str]]:
    return [(f"q{position}", query) for position, query in enumerate(QUERIES)]


def result_labelled() -> list[tuple[str, str]]:
    by_qid = dict(labelled())
    return [(qid, by_qid[qid]) for qid in RESULT_QIDS]


def corpus_bytes() -> bytes:
    return "".join(
        json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n"
        for row in CORPUS_ROWS
    ).encode("utf-8")


def queries_bytes() -> bytes:
    return "".join(f"{qid}\t{query}\n" for qid, query in labelled()).encode("utf-8")


def reference_environment(provenance: dict) -> dict:
    """The non-volatile half of `query_reference.provenance`."""
    return {
        "python": provenance["python"],
        "unicode": unicodedata.unidata_version,
        "sqlite": provenance["sqlite"],
        "regex": provenance["regex"],
        "jieba": provenance["jieba"],
        "pyuca": provenance["pyuca"],
        "sum": provenance["sum"],
        "query_workers": provenance["query_workers"],
        "sag_rank_sha256": provenance["extension_sha256"],
        "sag_rank_source_sha256": provenance["source_sha256"],
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--reference", type=Path, default=DEFAULT_REFERENCE)
    parser.add_argument("--golden", type=Path, default=DEFAULT_GOLDEN)
    args = parser.parse_args(argv)

    if not (args.reference / "sag2.py").is_file():
        print(f"export-golden: {args.reference} does not hold the reference sag2.py", file=sys.stderr)
        return 3

    sys.path.insert(0, str(HERE))
    import judge_reference  # noqa: E402  - local modules after the path insert
    import query_reference
    import reference

    sag2 = query_reference.import_query_reference(args.reference)
    rows = [dict(row) for row in CORPUS_ROWS]
    body = corpus_bytes()
    if len(rows) != 24:
        print(f"export-golden: the corpus holds {len(rows)} rows, not 24", file=sys.stderr)
        return 3
    if len(QUERIES) != 12:
        print(f"export-golden: the query set holds {len(QUERIES)} rows, not 12", file=sys.stderr)
        return 3

    work = Path(tempfile.mkdtemp(prefix="sag2-golden-"))
    try:
        db_path = work / "reference.sqlite"
        corpus_path = work / "corpus.jsonl"
        corpus_path.write_bytes(body)

        # Build once; the build surface's `match_query` expressions are compared
        # by the checker as the "expression" stage.
        build_surface, error = reference.build(sag2, rows, body, db_path, list(QUERIES))
        if error is not None:
            print(f"export-golden: the reference build failed: {error}", file=sys.stderr)
            return 3
        build = {
            "signature": build_surface["signature"],
            "chunks": build_surface["chunks"],
            "documents": build_surface["documents"],
            "freq_keys": build_surface["freq_keys"],
            "statistics": {
                key: value
                for key, value in build_surface["statistics"].items()
                if key != "raw"
            },
            "match_query": build_surface["match_query"],
        }

        environment = None
        query = {}
        for limit in QUERY_LIMITS:
            surface = query_reference.dump(
                sag2, rows, body, db_path, result_labelled(), limit, QUERY_MAX_HOPS
            )
            environment = surface["environment"]
            query[str(limit)] = {
                "queries": surface["queries"],
                "environment": {
                    "seed_k": surface["environment"]["seed_k"],
                    "expansion_term_limit": surface["environment"]["expansion_term_limit"],
                    "collator": surface["environment"]["pyuca"],
                },
            }

        # The pinned configuration is checked against the reference's own
        # signature: if the reference stops honouring it, export fails instead
        # of committing a judge surface the CI comparison cannot reproduce.
        defaults = judge_reference.defaults(sag2)
        if not (
            JUDGE_CONFIG["candidate_k"] >= 1
            and 1 <= JUDGE_CONFIG["seed_k"] <= defaults[1]
            and 1 <= JUDGE_CONFIG["expansion_term_limit"] <= defaults[2]
        ):
            print(
                "export-golden: the pinned judge configuration is outside the "
                f"reference's own seed/expansion limits {defaults}",
                file=sys.stderr,
            )
            return 3
        config = dict(JUDGE_CONFIG)
        fingerprint = reference.fingerprint(body)
        judge = {"config": config, "corpus_fingerprint": fingerprint, "hops": {}}
        for max_hops in JUDGE_MAX_HOPS:
            index = sag2.CorpusIndex(db_path, rows, fingerprint)
            try:
                surface = judge_reference.dump(sag2, index, result_labelled(), config, max_hops)
            finally:
                index.close()
            if surface["corpus_fingerprint"] != fingerprint:
                print(
                    "export-golden: the reference index certifies another corpus "
                    f"({surface['corpus_fingerprint']} != {fingerprint})",
                    file=sys.stderr,
                )
                return 3
            judge["hops"][str(max_hops)] = {
                "queries": surface["queries"],
                "environment": surface["environment"],
            }

        assert environment is not None
        provenance = reference_environment(environment)

        files = [
            write(args.golden, args.golden / "corpus.jsonl", body),
            write(args.golden, args.golden / "queries.tsv", queries_bytes()),
            write(
                args.golden,
                args.golden / "reference" / "build.json",
                json_compact(build).encode("utf-8"),
            ),
            write(
                args.golden,
                args.golden / "reference" / "query.json",
                json_compact(query).encode("utf-8"),
            ),
            write(
                args.golden,
                args.golden / "reference" / "judge.json",
                json_compact(judge).encode("utf-8"),
            ),
        ]
        manifest = {
            "format": FORMAT,
            "generator": "tools/differential/export_golden.py",
            "corpus_fingerprint": fingerprint,
            "corpus_documents": len(rows),
            "corpus_bytes": len(body),
            "parameters": {
                "index_workers": INDEX_WORKERS,
                "query_limits": list(QUERY_LIMITS),
                "query_max_hops": QUERY_MAX_HOPS,
                "result_qids": list(RESULT_QIDS),
                "judge_max_hops": list(JUDGE_MAX_HOPS),
                "judge_config": config,
            },
            "environment": {
                **provenance,
                "reference": {
                    "sag2_py_sha256": sha256((args.reference / "sag2.py").read_bytes()),
                    "sag2_rank_py_sha256": sha256((args.reference / "sag2_rank.py").read_bytes()),
                    "chunking_py_sha256": sha256((args.reference / "chunking.py").read_bytes()),
                },
            },
            "rejections": {
                "message": REJECTION_MESSAGE,
                "rows": REJECTIONS,
            },
            "files": files,
        }
        write(args.golden, args.golden / "manifest.json", json_text(manifest).encode("utf-8"))
    finally:
        shutil.rmtree(work, ignore_errors=True)

    total = sum(entry["bytes"] for entry in manifest["files"])
    print(f"export-golden: wrote {len(manifest['files'])} files, {total} bytes, to {args.golden}")
    for entry in manifest["files"]:
        print(f"  {entry['path']:<24} {entry['bytes']:>7}  {entry['sha256']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
