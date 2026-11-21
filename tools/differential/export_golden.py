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

The manifest's `selectors` block is the run set CI executes (limits, hops, the
per-configuration result qids, the judge configurations, the rejection probes
and the coverage selectors).  `ci_check.py` pins the same set in code and
refuses a manifest that differs in either direction, so a corrupted manifest
cannot silently drop a committed stage; `selectors_sha256` makes an edited
selector block visibly inconsistent with the digest even before that check.

Required environment: the reference's own interpreter, on this host CPython
3.10.18 with Unicode 13.0.0 (the `str.isalnum()` tables `diversity_tokens`
follows), plus `regex` (2026.9.3 here), `jieba` (0.42.1), SQLite and the
compiled `sag_rank` extension.  All of them are recorded in the manifest's
`environment`; `ci_check.py` pins the interpreter and Unicode versions.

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

# The judge stage's pinned narrow configuration: the existing harness's
# non-default set (`run.py` `JUDGE_CONFIGS`).  `candidate_k 7` keeps the final
# head below the ten-candidate DPP cap, `seed_k 3` narrows the carried frontier
# and `expansion_term_limit 5` the expansion list.  It exercises pool carry,
# the hop-2 evidence attach and the head slice on every replayed query while
# keeping the committed artifact small.
PINNED_JUDGE_CONFIG = {"candidate_k": 7, "seed_k": 3, "expansion_term_limit": 5}

# The port's documented defaults (`crates/sag2/src/lib.rs`).  The `defaults`
# record below is run by `ci_check.py` *without* the three CLI flags, so the
# port's own default constants are what the dump header has to report; a
# default-parameter drift is then a named `judge.parameters` divergence.
PORT_DEFAULTS = {"candidate_k": 100, "seed_k": 10, "expansion_term_limit": 20}

# The judge records the golden carries: a name, the configuration, the queries
# replayed under it, and whether `ci_check.py` passes the parameters explicitly
# (`pinned`) or lets the port's defaults bind (`defaults`).
JUDGE_RECORDS = (
    {
        "name": "pinned",
        "config": PINNED_JUDGE_CONFIG,
        "qids": ("q0", "q1", "q2", "q6", "q8", "q9", "q10"),
        "explicit_flags": True,
    },
    {
        "name": "defaults",
        "config": PORT_DEFAULTS,
        "qids": ("q0", "q12"),
        "explicit_flags": False,
    },
)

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
    # A present `path: null`: falsy for the reference (`chunking.py:67`), so the
    # Markdown branch is taken exactly like `""` and the absent key.  A
    # regression that reads null as an absent *and* non-Markdown path would
    # change this row's chunks and headings.
    {
        "title": "Null path markdown",
        "text": "# Null heading\n\nnull path body.",
        "path": None,
    },
    # `diversity_tokens` is CPython's `str.isalnum()` (via `[^\W_]`), not the
    # `regex` module's `\p{L}` class.  U+A7DC and U+105C0 were assigned after
    # Unicode 13: CPython 3.10's `isalnum()` says no, `regex` 2026.9.3's `\p{L}`
    # says yes.  They must not become terms, so a regression to the regex class
    # adds terms to `statistics.frequencies` and `diversity_idf`.
    {"title": "Alnum class \ua7dc \U000105c0", "text": "\ua7dc x \U000105c0 y"},
]

# The default-parameter judge record needs a query whose hop-0 retrieval exceeds
# the ten-candidate head slice and whose hop 2 has more incoming candidates than
# `take(20)` keeps, so `protected` (hop 0's first five), `rank_dpp(final[:10])`
# and the hop-2 cap actually bind.  Three groups keep each hop's retrieval
# disjoint from the previous hop's: "anchor" retrieves group A, A's seed
# sentences expand to "alpha" (group B), and B's seed sentences expand to
# "delta" (group C).
BROAD_ANCHOR_DOCUMENTS = [
    {"title": f"Anchor document {index:02d}", "text": "anchor alpha"} for index in range(12)
]
BROAD_ALPHA_DOCUMENTS = [
    {"title": f"Alpha document {index:02d}", "text": "alpha delta"} for index in range(12)
]
BROAD_DELTA_DOCUMENTS = [
    {"title": f"Delta document {index:02d}", "text": "delta"} for index in range(21)
]
CORPUS_ROWS.extend(BROAD_ANCHOR_DOCUMENTS)
CORPUS_ROWS.extend(BROAD_ALPHA_DOCUMENTS)
CORPUS_ROWS.extend(BROAD_DELTA_DOCUMENTS)

# The query shapes B2-n / Q-1 / Q-2 named: quote, NEAR, `*`, CJK, combining
# marks, mixed case, the 80-term cap and the empty expression.  The whole set
# feeds the build stage's `match_query` comparison.  `q12` is the wide query
# whose hop-0 retrieval binds the search loop's candidate caps (see
# `BROAD_*_DOCUMENTS`); it is replayed only by the `defaults` judge record.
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
    "anchor",
]

# The query stage (`sag2-bench dump`) replays only the queries both sides
# evaluate cleanly.  The quote, `NEAR` and `*` shapes are expression-level
# checks: the reference's `retrieve_expansion` builds a malformed FTS5 `OR`
# expression for them and raises (the build-stage `match_query` comparison
# still covers their expressions).  The combining/alias queries are excluded
# from the *query* stage because `query.term.meta` is an ordered list and the
# reference's absent `pyuca` orders score ties by code point; the judge stage
# does not encode that tie either - this golden records no reference-side
# collation item - so both shapes remain build-stage-only, in `queries.tsv` and
# `match_query`.  (`q12` belongs to the `defaults` judge record, not here.)
RESULT_QIDS = ("q0", "q1", "q2", "q6", "q8", "q9", "q10")

# The rows both implementations must reject on the documented path.  The
# reference raises `ValueError("Corpus row N needs non-empty title and text")`;
# the port exits 3 with `BuildError::EmptyDocument` and writes no index content
# (the output file, if created, holds no `chunks` table and no `metadata` row).
REJECTIONS = [
    {"name": "empty-title", "row": {"title": "", "text": "body"}},
    {"name": "whitespace-title", "row": {"title": " \t\u001c\u00a0", "text": "body"}},
    {"name": "empty-text", "row": {"title": "title", "text": ""}},
    {"name": "whitespace-text", "row": {"title": "title", "text": " \n\t\u001c\u00a0"}},
]
REJECTION_MESSAGE = "needs non-empty title and text"

# The coverage selectors: the corpus must keep the codepoints and the row shape
# whose classes the build surfaces encode (`ci_check.py` scans for them).
ISALNUM_CODEPOINTS = ("U+A7DC", "U+105C0")
REQUIRES_NULL_PATH = True

# The `selectors` block's digest, and the manifest format `ci_check.py` reads.
FORMAT = 2


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def json_text(value) -> str:
    """Canonical indented JSON (the manifest): sorted keys, one trailing newline."""
    return json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True) + "\n"


def json_compact(value) -> str:
    """Canonical compact JSON (the reference dumps).

    Sorted keys and no insignificant whitespace: the reference surfaces are
    large, and the golden's size budget matters more than literal line diffs.
    `ci_check.py` names every differing item, and the README documents the
    `jq -S .` recipe for diffing a refresh.
    """
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n"


def selectors(context_block: dict) -> dict:
    """The run set CI executes; `ci_check.py` pins the identical block."""
    return {
        "index_workers": INDEX_WORKERS,
        "query_limits": list(QUERY_LIMITS),
        "query_max_hops": QUERY_MAX_HOPS,
        "result_qids": list(RESULT_QIDS),
        "judge_max_hops": list(JUDGE_MAX_HOPS),
        "judge_configs": [
            {
                "name": record["name"],
                "config": dict(record["config"]),
                "qids": list(record["qids"]),
                "explicit_flags": record["explicit_flags"],
            }
            for record in JUDGE_RECORDS
        ],
        "context": context_block,
        "rejections": {
            "message": REJECTION_MESSAGE,
            "names": [probe["name"] for probe in REJECTIONS],
        },
        "coverage": {
            "isalnum_codepoints": list(ISALNUM_CODEPOINTS),
            "requires_null_path": REQUIRES_NULL_PATH,
        },
    }


def json_ordered(value) -> str:
    """Compact JSON with the *insertion* order of every object.

    The context document carries `search_history` and `previous_decisions`,
    which the judge state copies verbatim (`sag2.py:834-836`): their key order
    is part of the compared bytes, so the committed file may not sort them.
    Determinism comes from the construction being deterministic, not from a
    key sort.
    """
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")) + "\n"


def selectors_digest(value: dict) -> str:
    canonical = json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    return sha256(canonical.encode("utf-8"))


def describe(root: Path, path: Path, data: bytes) -> dict:
    """The manifest entry for one file (path relative to the golden root)."""
    return {"path": path.relative_to(root).as_posix(), "bytes": len(data), "sha256": sha256(data)}


def write(root: Path, path: Path, data: bytes) -> dict:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return describe(root, path, data)


def labelled() -> list[tuple[str, str]]:
    return [(f"q{position}", query) for position, query in enumerate(QUERIES)]


def labelled_subset(qids) -> list[tuple[str, str]]:
    by_qid = dict(labelled())
    return [(qid, by_qid[qid]) for qid in qids]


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


def binding_counts(record: dict) -> dict:
    """The search-loop caps the wide judge record has to keep binding.

    `hop0` is the hop-0 retrieval count: `protected` takes its first five and
    `finish` slices `ranked()[:10]` before `rank_dpp`, so both bind once it
    exceeds ten.  `hop2` is the hop-2 retrieval count: `retrieve_expansion`
    excludes every already-scored id, so all of them are incoming and
    `take(20)` truncates above twenty.  `kept` is how many incoming ids the
    hop-2 pool actually holds after that truncation.
    """
    retrievals = {
        entry["record"]["hop"]: entry["record"]
        for entry in record.get("trace") or []
        if entry.get("kind") == "retrieval"
    }
    pools = record.get("pool_ids") or []
    scored_before: set[int] = set()
    for pool in pools[:2]:
        scored_before.update(pool)
    kept = sum(1 for chunk in pools[2] if chunk not in scored_before) if len(pools) > 2 else 0
    return {
        "hop0": len(record.get("baseline") or []),
        "hop2": (retrievals.get(2) or {}).get("count", 0),
        "kept": kept,
        "final": len(record.get("candidates") or []),
    }


def prune(root: Path, keep: set[str]) -> int:
    """Delete files under `root` that the manifest does not list."""
    removed = 0
    for path in sorted(root.rglob("*"), reverse=True):
        if path.is_dir():
            if not any(path.iterdir()):
                path.rmdir()
            continue
        name = path.relative_to(root).as_posix()
        if name not in keep:
            path.unlink()
            removed += 1
    return removed


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--reference", type=Path, default=DEFAULT_REFERENCE)
    parser.add_argument("--golden", type=Path, default=DEFAULT_GOLDEN)
    args = parser.parse_args(argv)

    if not (args.reference / "sag2.py").is_file():
        print(f"export-golden: {args.reference} does not hold the reference sag2.py", file=sys.stderr)
        return 3

    sys.path.insert(0, str(HERE))
    import contexts  # noqa: E402  - local modules after the path insert
    import judge_reference
    import query_reference
    import reference
    from ci_check import SIZE_LIMIT  # noqa: E402  - the checker owns the budget

    sag2 = query_reference.import_query_reference(args.reference)
    rows = [dict(row) for row in CORPUS_ROWS]
    body = corpus_bytes()
    if len(QUERIES) != 13:
        print(f"export-golden: the query set holds {len(QUERIES)} rows, not 13", file=sys.stderr)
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
        if set(build["match_query"]) != {query for _, query in labelled()}:
            print(
                "export-golden: the build surface does not carry an expression for "
                "every query",
                file=sys.stderr,
            )
            return 3

        environment = None
        query = {}
        for limit in QUERY_LIMITS:
            surface = query_reference.dump(
                sag2, rows, body, db_path, labelled_subset(RESULT_QIDS), limit, QUERY_MAX_HOPS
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

        # The record parametrisation is checked against the reference's own
        # signature: if the reference stops honouring it, export fails instead
        # of committing a judge surface the CI comparison cannot reproduce.
        defaults = judge_reference.defaults(sag2)
        if defaults != (
            PORT_DEFAULTS["candidate_k"],
            PORT_DEFAULTS["seed_k"],
            PORT_DEFAULTS["expansion_term_limit"],
        ):
            print(
                "export-golden: the reference's default judge parameters "
                f"{defaults} are not the port defaults {PORT_DEFAULTS}",
                file=sys.stderr,
            )
            return 3
        if not (
            PINNED_JUDGE_CONFIG["candidate_k"] >= 1
            and 1 <= PINNED_JUDGE_CONFIG["seed_k"] <= defaults[1]
            and 1 <= PINNED_JUDGE_CONFIG["expansion_term_limit"] <= defaults[2]
        ):
            print(
                "export-golden: the pinned judge configuration is outside the "
                f"reference's own seed/expansion limits {defaults}",
                file=sys.stderr,
            )
            return 3

        fingerprint = reference.fingerprint(body)
        judge = {"corpus_fingerprint": fingerprint, "configs": []}
        bindings = None
        for record in JUDGE_RECORDS:
            entry = {
                "name": record["name"],
                "config": dict(record["config"]),
                "qids": list(record["qids"]),
                "explicit_flags": record["explicit_flags"],
                "hops": {},
            }
            for max_hops in JUDGE_MAX_HOPS:
                index = sag2.CorpusIndex(db_path, rows, fingerprint)
                try:
                    surface = judge_reference.dump(
                        sag2, index, labelled_subset(record["qids"]), record["config"], max_hops
                    )
                finally:
                    index.close()
                if surface["corpus_fingerprint"] != fingerprint:
                    print(
                        "export-golden: the reference index certifies another corpus "
                        f"({surface['corpus_fingerprint']} != {fingerprint})",
                        file=sys.stderr,
                    )
                    return 3
                entry["hops"][str(max_hops)] = {
                    "queries": surface["queries"],
                    "environment": surface["environment"],
                }
            judge["configs"].append(entry)

            # The widest record must keep the search loop's caps binding; a
            # corpus edit that narrows it is refused here, not in CI.
            if record["name"] == "defaults":
                counts = binding_counts(entry["hops"][str(max(JUDGE_MAX_HOPS))]["queries"]["q12"])
                bindings = counts
                if (
                    counts["hop0"] < 11
                    or counts["hop2"] <= 20
                    or counts["kept"] != 20
                    or counts["final"] <= 10
                ):
                    print(
                        "export-golden: the defaults judge record no longer binds the "
                        f"search caps (hop0 {counts['hop0']} >= 11, hop2 "
                        f"{counts['hop2']} > 20, kept {counts['kept']} == 20, final "
                        f"{counts['final']} > 10)",
                        file=sys.stderr,
                    )
                    return 3

        # --- the multi-turn `context` matrix (`plans/context-parity.md` §4-§6).
        by_qid = dict(labelled())
        if contexts.GOLDEN_QID not in by_qid:
            print(
                f"export-golden: the context cell qid {contexts.GOLDEN_QID!r} is not "
                "in the query set",
                file=sys.stderr,
            )
            return 3
        lookup = contexts.lookup_from_index(db_path)
        context_query = by_qid[contexts.GOLDEN_QID]
        index = sag2.CorpusIndex(db_path, rows, fingerprint)
        try:
            base_surface = judge_reference.dump(
                sag2,
                index,
                [(contexts.GOLDEN_QID, context_query)],
                contexts.CONTEXT_CONFIG,
                2,
            )
            if base_surface["corpus_fingerprint"] != fingerprint:
                print(
                    "export-golden: the context turn certifies another corpus "
                    f"({base_surface['corpus_fingerprint']} != {fingerprint})",
                    file=sys.stderr,
                )
                return 3
            base = base_surface["queries"][contexts.GOLDEN_QID]
            try:
                cells = contexts.build(base, lookup, context_query)
            except ValueError as error:
                print(f"export-golden: {error}", file=sys.stderr)
                return 3
            records: dict[str, dict] = {}
            for cell in cells:
                surface = judge_reference.dump(
                    sag2,
                    index,
                    [(contexts.GOLDEN_QID, context_query)],
                    contexts.CONTEXT_CONFIG,
                    cell["max_hops"],
                    context=cell["context"],
                )
                if surface["corpus_fingerprint"] != fingerprint:
                    print(
                        "export-golden: a context cell certifies another corpus "
                        f"({surface['corpus_fingerprint']} != {fingerprint})",
                        file=sys.stderr,
                    )
                    return 3
                cell["queries"] = {
                    contexts.GOLDEN_QID: surface["queries"][contexts.GOLDEN_QID]
                }
                records[cell["name"]] = cell["queries"][contexts.GOLDEN_QID]
            try:
                branches = contexts.check_branches(cells, records)
            except contexts.BranchError as error:
                print(
                    f"export-golden: the context matrix is vacuous: {error}",
                    file=sys.stderr,
                )
                return 3
        finally:
            index.close()
        context_document = {
            "corpus_fingerprint": fingerprint,
            "config": dict(contexts.CONTEXT_CONFIG),
            "qid": contexts.GOLDEN_QID,
            "query": context_query,
            "collator": base_surface["environment"]["collator"],
            "branches": branches,
            "cells": [
                {
                    "name": cell["name"],
                    "qid": cell["qid"],
                    "max_hops": cell["max_hops"],
                    # The static branch is the manifest's selector; the
                    # data-dependent part (which ids the merge must overlap) is
                    # an assertion, because it changes with the corpus.
                    "branch": spec["branch"],
                    "assertions": (
                        {"merge": cell["branch"]["merge"]}
                        if "merge" in (cell.get("branch") or {})
                        else {}
                    ),
                    "context": cell["context"],
                    "queries": cell["queries"],
                }
                for cell, spec in zip(cells, contexts.selector_cells(cells))
            ],
        }

        assert environment is not None and bindings is not None
        provenance = reference_environment(environment)
        selector_block = selectors(
            {
                "config": dict(contexts.CONTEXT_CONFIG),
                "qid": contexts.GOLDEN_QID,
                "cells": contexts.selector_cells(cells),
            }
        )

        planned = [
            (args.golden / "corpus.jsonl", body),
            (args.golden / "queries.tsv", queries_bytes()),
            (
                args.golden / "reference" / "build.json",
                json_compact(build).encode("utf-8"),
            ),
            (
                args.golden / "reference" / "query.json",
                json_compact(query).encode("utf-8"),
            ),
            (
                args.golden / "reference" / "judge.json",
                json_compact(judge).encode("utf-8"),
            ),
            (
                args.golden / "reference" / "context.json",
                json_ordered(context_document).encode("utf-8"),
            ),
        ]
        files = [describe(args.golden, path, data) for path, data in planned]
        manifest = {
            "format": FORMAT,
            "generator": "tools/differential/export_golden.py",
            "corpus_fingerprint": fingerprint,
            "corpus_documents": len(rows),
            "corpus_bytes": len(body),
            "selectors": selector_block,
            "selectors_sha256": selectors_digest(selector_block),
            "environment": {
                **provenance,
                "reference": {
                    "sag2_py_sha256": sha256((args.reference / "sag2.py").read_bytes()),
                    "sag2_rank_py_sha256": sha256((args.reference / "sag2_rank.py").read_bytes()),
                    "chunking_py_sha256": sha256((args.reference / "chunking.py").read_bytes()),
                },
            },
            "classes": {
                "isalnum": {
                    "codepoints": list(ISALNUM_CODEPOINTS),
                    "decides": (
                        "CPython 3.10.18 str.isalnum() (Unicode 13.0.0); the regex "
                        "module's \\p{L} includes both, so a diversity_tokens "
                        "regression to the regex class adds terms"
                    ),
                },
                "path": {
                    "null": "a present null path takes the Markdown branch (chunking.py:67)"
                },
            },
            "rejections": {
                "message": REJECTION_MESSAGE,
                "rows": REJECTIONS,
            },
            "files": files,
        }
        manifest_bytes = json_text(manifest).encode("utf-8")
        total = sum(entry["bytes"] for entry in files) + len(manifest_bytes)
        if total > SIZE_LIMIT:
            print(
                f"export-golden: the golden would be {total} bytes, over the "
                f"{SIZE_LIMIT}-byte budget; nothing was written",
                file=sys.stderr,
            )
            return 3
        for path, data in planned:
            write(args.golden, path, data)
        write(args.golden, args.golden / "manifest.json", manifest_bytes)

        keep = {entry["path"] for entry in files} | {"manifest.json"}
        removed = prune(args.golden, keep)
        if removed:
            print(f"export-golden: pruned {removed} stale file(s) from {args.golden}")
        leftovers = sorted(
            path.relative_to(args.golden).as_posix()
            for path in args.golden.rglob("*")
            if path.is_file() and path.relative_to(args.golden).as_posix() not in keep
        )
        if leftovers:
            print(
                f"export-golden: {args.golden} still holds files the manifest does not "
                f"list: {leftovers}",
                file=sys.stderr,
            )
            return 3
    finally:
        shutil.rmtree(work, ignore_errors=True)

    print(f"export-golden: wrote {len(manifest['files'])} files, {total} bytes, to {args.golden}")
    for entry in manifest["files"]:
        print(f"  {entry['path']:<24} {entry['bytes']:>7}  {entry['sha256']}")
    print(
        "  bindings: hop0 "
        f"{bindings['hop0']} hits, hop2 {bindings['hop2']} incoming -> kept "
        f"{bindings['kept']}, final {bindings['final']} candidates"
    )
    print(
        f"  context: {branches['cells']} cells, {branches['states']} states, "
        f"merge hops {branches['merge_hops']}, heading "
        f"{branches['heading_present']}/{branches['heading_absent']}, "
        f"previous_jev_score states {branches['previous_jev_score_states']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
