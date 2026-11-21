"""Seeded adversarial corpora for the Rust <-> Python differential harness.

Every row is a JSONL corpus row (`sag2-cli build`'s input shape, `sag2.py`'s
`corpus` list): `title`, `text`, optional `path`, optional `idx`.  Generation
is a pure function of the seed: the same seed yields the same bytes, in the
same order.

The anchor rows below pin one document per adversarial dimension from
`plans/b2n-differential-fuzz.md`; the seeded filler only repeats them with
varying lengths so a seed is larger than the anchor set without becoming a
second, different corpus.  `INDEX_STATES` documents the three `idx` shapes the
plan names; the invalid corpus families are separate because the reference
build rejects them (`sag2.py:288`) and only their rejection is comparable.
"""

from __future__ import annotations

import json
import random
from pathlib import Path

# Documents per seed.  The plan asks for at least 200.  210 stays below the
# 256-document prepare batch both builds use (`build.rs`
# `PREPARE_BATCH_DOCUMENTS`, `sag2.py`'s `islice(inputs, 256)`), so a seed only
# crosses that boundary when `run.py --documents` asks for it.
DOCUMENTS_PER_SEED = 210

# The plan's `idx` dimension: key absent, present JSON null, present text.
IDX_STATES = ("absent", "null", "text")

CJK = "内存安全所有权借用生命周期编译器运行时并发线程锁事务索引检索文档句子语义向量排序"

WORDS = [
    "ownership",
    "borrow",
    "lifetime",
    "compiler",
    "runtime",
    "concurrency",
    "thread",
    "lock",
    "transaction",
    "index",
    "retrieval",
    "document",
    "sentence",
    "semantic",
    "vector",
    "ranking",
    "differential",
    "fuzz",
    "corpus",
    "chunk",
]

ASTRAL = ["😀", "🚀", "🧪", "🧬", "𝐀", "𝐁𝐂", "𝕏", "𐐀", "𝔄"]

# Code points assigned after Unicode 15.0.0 (the reference interpreter's
# `unicodedata` and the port's pinned tables).  The Python `regex` module's
# `\p{L}` tables include them; CPython's `str.isalnum()` does not.
UNICODE_16 = ["\ua7dc", "\U000105c0", "\U00010d40", "\U0001e5d0"]

# `CorpusIndex.match_query` probes.  The set covers the plan's required shapes
# (`"`, `NEAR`, `*`, CJK, combining marks, mixed case) plus the alias-driven
# `repair_names` path: each alias key that the anchor titles create is queried
# in both its folded and its surface spelling.
QUERIES = [
    'İstanbul "NEAR" * 内存 Rust',
    "München",
    "MÜNCHEN",
    "munchen",
    "straße “quoted” ﬁle",
    "e\u0301 日本語 ＮＥＡＲ",
    'a"b NEAR(c d) *',
    "Zürich ZURICH zurich",
    "ß ﬁ Ƛ İ ı",
    "内存 安全 所有权",
    "NEAR/3 (a b)",
    "phrase* *wild",
    "😀 𝐀 𐐀",
    "cafe",
    "Café",
    "CAFE",
    "CAFÉ",
    "angstrom",
    "Ångström",
    "istanbul",
    "Istanbul",
    "combine e",
    "combine é",
    "MÜNCHEN 内存",
]

# The boundary shapes the query stage must reach: an empty expression (both
# sides build `""` and SQLite refuses it), a single token, and a query with more
# distinct tokens than `match_query`'s 80-term cap (the first 80 survive, so the
# hop still ranks and expands).  `--limit 1` / `--limit 100` are separate runs
# (`run.QUERY_LIMITS`), not queries.
EMPTY_QUERY = ""
SINGLE_TOKEN_QUERY = "Rust"
CAP_QUERY = "Rust ownership " + " ".join(f"tok{index}" for index in range(100))
CAP_QUERY_TOKENS = len(CAP_QUERY.split())
CAP_QUERY_TERMS = 80

# The queries the query-result differential replays on every seed corpus.  They
# are anchored in the shared anchor rows (`_anchors`), so every seed answers
# them from the same documents and a divergence is not seed-specific noise.
# Both sides evaluate `match_query`, so a query that tokenises to nothing is
# compared as a two-sided refusal rather than skipped.
QUERY_SET = [
    "内存 安全 所有权 借用",
    "Rust ownership borrow checker",
    "München Zürich",
    "Straße ﬁle",
    "Overlap doc sentence",
    "Markdown 文档 标题",
    "Café Ångström İstanbul",
    "differential corpus chunk ranking",
    EMPTY_QUERY,
    SINGLE_TOKEN_QUERY,
    CAP_QUERY,
]

# The pruning corpus (`sag2.py:500-520`).  The branch needs `limit >= 100`, at
# least eight quoted phrases and one IDF per phrase.  Every document holds the
# eight two-character words three times, so every IDF sits on the 1e-6 floor
# and the restricted ranking reaches the limit with a weakest score above
# `2.2 * sum(unselected IDFs)`: the branch runs and accepts.
#
# The accepted result is provably the same ranking as the fallback whenever the
# branch accepts and the restricted set has at least `limit` rows: the bound is
# `2.2 * sum(unselected IDFs)`, and `2.2` is BM25's per-term ceiling (`k1 + 1`,
# `sag_rank.c`), so a document matching only the unselected phrases scores at
# most the bound while the 100th restricted document scores strictly above it.
# No extra rows can therefore change the accepted ids/scores; the observable
# contract of this corpus is the decision itself (`accepted`, and the other two
# outcomes on the seed queries), which `run_prune` asserts.
PRUNE_QUERY = "内存 安全 借用 编译 运行 并发 线程 事务"
PRUNE_UNIT = "内存安全借用编译运行并发线程事务。"
PRUNE_DOCUMENTS = 160


def prune_corpus() -> tuple[list[dict], list[str]]:
    """A corpus whose single query makes the pruning branch accept."""
    rows = [
        {
            "title": f"Prune {position} 文档",
            "text": PRUNE_UNIT * 3 + f"第{position}号附加句子。",
        }
        for position in range(PRUNE_DOCUMENTS)
    ]
    return rows, [PRUNE_QUERY]


_INVALID_VALID = {"title": "valid row", "text": "a valid body"}
_INVALID = {
    # `sag2.py:286-290` / `build.rs` EmptyDocument.
    "empty-title": {"title": "", "text": "body"},
    "whitespace-title": {"title": " \t\u001c\u00a0", "text": "body"},
    "empty-text": {"title": "title", "text": ""},
    "whitespace-text": {"title": "title", "text": " \n\t\u001c\u00a0"},
}


def cjk_sentence(rng: random.Random, length: int | None = None) -> str:
    return "".join(rng.choice(CJK) for _ in range(length or rng.randint(4, 18))) + "。"


def latin_sentence(rng: random.Random, length: int | None = None) -> str:
    return " ".join(rng.choice(WORDS) for _ in range(length or rng.randint(3, 9))) + "."


def mixed_paragraph(rng: random.Random) -> str:
    return cjk_sentence(rng) + " " + latin_sentence(rng) + " " + cjk_sentence(rng)


def _anchors() -> list[dict]:
    """One document per plan dimension, fixed across seeds."""
    overlap_unit = "句子 overlap. "  # 13 chars, no newline
    overlap_text = "# Overlap heading\n\n" + overlap_unit * 120 + "\n\n## 次级\n\n" + overlap_unit * 120
    astral_long = ("𝐀𝐁𝐂 emoji 😀 内存. " * 160)[:3600]
    return [
        {"title": "纯中文标题", "text": "内存安全。所有权模型。借用检查器。"},
        {
            "title": "CJK + Latin 混排",
            "text": "Rust 的所有权模型保证内存安全。Borrow checker 在编译期工作。\n"
            "第二段 mixing 中英文 words 与标点！Third sentence ends here.",
        },
        {
            "title": "Astral 😀 𝐀𝐁𝐂 𐐀",
            "text": "emoji 😀🚀🧬 and math 𝐀𝐁𝐂𝕏 and Deseret 𐐀 plus ✈️ variation selector.",
        },
        {
            "title": "Combining e\u0301",
            "text": "precomposed é vs e\u0301; standalone \u0301 at the start; a\u0308 n\u0303 "
            "o\u0328; Hangul jamo \u1100\u1161\u11a8 and syllable 각.",
        },
        {
            "title": "Turkish İstanbul",
            "text": "İstanbul İzmir ß straße ﬁle Ƛ test.",
        },
        {"title": "Straße ﬁle", "text": "Straße STRASSE strasse ﬁle FILE file ẞ."},
        {
            "title": "Unicode 16 additions",
            "text": "after Unicode 15: " + " ".join(UNICODE_16) + " in prose.",
        },
        {
            "title": "Markdown 文档",
            "text": "---\ntitle: front\n---\n\n# 主标题\n\n段落 one.\n\n## 子标题 ##\n\n"
            "- item a\n- item b\n\n```rust\nfn main() {}\n```\n\n### 三级\n\n尾段 with `code`.",
            "path": "notes.md",
        },
        {
            "title": "Nested MD dir",
            "text": "# A\n\nbody A.\n\n## B\n\nbody B.\n\n### C\n\nbody C.",
            "path": "docs/deep/path.markdown",
        },
        {"title": "Upper MD", "text": "# Upper heading\n\nbody.", "path": "UPPER.MD"},
        {
            "title": "Code file",
            "text": "def f(x):\n    return x + 1\n\nclass A:\n    pass\n",
            "path": "mod.py",
        },
        {"title": "Dockerfile doc", "text": "FROM scratch\nRUN echo hi\n", "path": "Dockerfile"},
        {"title": "Makefile doc", "text": "all:\n\techo build\n", "path": "Makefile"},
        {"title": "JSON doc", "text": '{"a":1,"b":[2,3]}\n', "path": "data.json"},
        {"title": "Suffix dot", "text": "# not a heading\n\nplain text.", "path": "file."},
        {"title": "Dot path", "text": "# not a heading either\n\nplain text.", "path": "."},
        # The empty-string path is falsy in Python, so `chunk_document` falls
        # back to `document.md` (markdown) on the reference side.
        {
            "title": "Empty path markdown-shaped",
            "text": "# Heading one\n\nbody text here.\n\n## Sub\n\nmore body.",
            "path": "",
        },
        {"title": "Null path markdown-shaped", "text": "# Heading one\n\nbody text here.", "path": None},
        {"title": "Absent path markdown-shaped", "text": "# Heading one\n\nbody text here."},
        # `chunking.py:67` resolves the suffix through `Path(path)`, which
        # drops trailing separators and skips `.` segments: `PurePath("x.md/")
        # .name == "x.md"`, so the Markdown branch is taken.  A trailing
        # separator is not a suffix, and `/`, `.md/`, `.markdown//` have none.
        {
            "title": "Trailing slash md",
            "text": "# Heading one\n\nbody text here.\n\n## Sub\n\nmore body.",
            "path": "x.md/",
        },
        {
            "title": "Trailing slash dot slash md",
            "text": "# Nested heading\n\nnested body.",
            "path": "./x.md/",
        },
        {
            "title": "Trailing dot segment md",
            "text": "# Collapsed heading\n\ncollapsed body.",
            "path": "x.md/.",
        },
        {"title": "Trailing slash dotfile", "text": "# not a heading\n\nplain text.", "path": ".md/"},
        {
            "title": "Double trailing slash dotfile",
            "text": "# not a heading\n\nplain text.",
            "path": ".markdown//",
        },
        {"title": "Root path", "text": "# not a heading\n\nplain text.", "path": "/"},
        {
            "title": "Trailing space after slash",
            "text": "# not a heading\n\nplain text.",
            "path": "x.md/ ",
        },
        {"title": "无路径 long line", "text": "x" * 3000},
        {"title": "Minified", "text": ("word " * 900).strip()},
        {"title": "CRLF doc", "text": "first line.\r\nsecond line!\r\nthird?"},
        {"title": "CR only", "text": "alpha.\rbeta.\rgamma."},
        {"title": "Single char lines", "text": "a\nb\nc\nd\ne\nf\ng\nh\n"},
        {"title": "Tabs and spaces", "text": "a\tb\tc\n   \n\t\nlast line."},
        {"title": "Duplicated", "text": "same body text"},
        {"title": "Duplicated", "text": "same body text"},
        # Exact duplicate of the first row: the build keeps the gap.
        {"title": "纯中文标题", "text": "内存安全。所有权模型。借用检查器。"},
        {"title": "  padded title  ", "text": "leading and trailing spaces in title."},
        {"title": "\tpadded title\t", "text": "leading and trailing spaces in title."},
        {"title": "line one\nline two", "text": "title contains a newline."},
        {"title": "Overlap doc", "text": overlap_text, "path": "overlap.md"},
        {"title": "Astral long", "text": astral_long},
        {"title": "Idx empty", "text": "empty idx string", "idx": ""},
        {"title": "Idx underscores", "text": "multi underscore idx", "idx": "a_b_c"},
        {"title": "Idx zero", "text": "zero suffix idx", "idx": "id_0"},
        {"title": "Idx unicode", "text": "unicode idx", "idx": "文档_7"},
        {"title": "Idx null", "text": "null idx", "idx": None},
        {"title": "Idx digits", "text": "digit idx", "idx": "007"},
        # Alias anchors: one title per folding group, so `aliases` is non-empty
        # and `match_query` exercises `repair_names`.
        {"title": "Café", "text": "coffee house."},
        {"title": "Ångström", "text": "unit of length."},
        {"title": "İstanbul", "text": "city on the Bosphorus."},
        {"title": "München", "text": "Bavarian capital."},
        {"title": "Zürich", "text": "Swiss city."},
        {"title": "ZURICH", "text": "Swiss city uppercase."},
        {"title": "Combine e\u0301", "text": "accented combiner."},
        {"title": "Müller", "text": "common surname."},
        {"title": "Søren", "text": "Danish name."},
        {"title": "Łódź", "text": "Polish city."},
        {"title": "ﬁle", "text": "ligature title."},
        {"title": "STRAẞE", "text": "capital sharp s."},
    ]


def _filler(rng: random.Random, position: int) -> dict:
    kind = position % 12
    if kind == 0:
        return {
            "title": cjk_sentence(rng, rng.randint(2, 6))[:-1],
            "text": "".join(cjk_sentence(rng) for _ in range(rng.randint(1, 8))),
        }
    if kind == 1:
        return {
            "title": cjk_sentence(rng, 4)[:-1] + " " + rng.choice(WORDS),
            "text": "\n".join(mixed_paragraph(rng) for _ in range(rng.randint(1, 4))),
        }
    if kind == 2:
        return {
            "title": "Astral " + rng.choice(ASTRAL) + " " + rng.choice(WORDS),
            "text": " ".join(rng.choice(ASTRAL) for _ in range(rng.randint(2, 8)))
            + " "
            + latin_sentence(rng),
        }
    if kind == 3:
        base = rng.choice(["e\u0301", "a\u0308", "o\u0328", "n\u0303", "İ", "ı\u0307", "\u0301x", "\u1100\u1161"])
        return {
            "title": "Combine " + base + " " + rng.choice(WORDS),
            "text": f"start {base} middle ß ﬁ Ƛ e\u0301\u0302 end.",
        }
    if kind == 4:
        title = rng.choice(["München", "MÜNCHEN", "Munchen", "Zürich", "ZÜRICH", "Ångström", "Angstrom"])
        return {"title": f"{title} {position}", "text": "alias probe " + latin_sentence(rng)}
    if kind == 5:
        level = rng.randint(1, 6)
        return {
            "title": f"MD {position}",
            "text": "#" * level
            + f" 标题 {position}\n\n"
            + "\n\n".join(cjk_sentence(rng) + " " + latin_sentence(rng) for _ in range(rng.randint(1, 4))),
            "path": "doc.md",
        }
    if kind == 6:
        return {
            "title": f"PY {position}",
            "text": "import os\n\n\ndef g(y):\n    return os.path.join(y, 'x')\n",
            "path": "m.py",
        }
    if kind == 7:
        text = (mixed_paragraph(rng) + " ") * 200
        return {"title": f"Long {position}", "text": text[: rng.randint(2200, 4000)]}
    if kind == 8:
        return {"title": f"Mini {position}", "text": " ".join(rng.choice(WORDS) for _ in range(rng.randint(100, 600)))}
    if kind == 9:
        return {
            "title": f"CRLF {position}",
            "text": "\r\n".join(cjk_sentence(rng) + " " + latin_sentence(rng) for _ in range(rng.randint(1, 5))),
        }
    if kind == 10:
        return {
            "title": f"One {position}",
            "text": "\n".join(rng.choice("abcdefg") for _ in range(rng.randint(1, 10))),
        }
    idx = rng.choice([None, f"id_{position}", f"doc_{position}_x"])
    row = {"title": f"Idx filler {position}", "text": "filler body " + latin_sentence(rng)}
    if idx is not None:
        row["idx"] = idx
    return row


def corpus(seed: int, size: int = DOCUMENTS_PER_SEED) -> list[dict]:
    """`size` deterministic rows for `seed` (anchors first, then filler)."""
    rng = random.Random(seed)
    rows = _anchors()
    position = 0
    while len(rows) < size:
        rows.append(_filler(rng, position))
        position += 1
    return rows[:size]


def invalid_corpora() -> dict[str, list[dict]]:
    """Corpora both builds must reject, one row family each."""
    return {
        name: [_INVALID_VALID, dict(row)] for name, row in _INVALID.items()
    }


def write(path: Path, rows: list[dict]) -> bytes:
    """Write `rows` as compact JSONL and return the bytes written."""
    text = "".join(
        json.dumps(row, ensure_ascii=False, separators=(",", ":")) + "\n" for row in rows
    )
    data = text.encode("utf-8")
    path.write_bytes(data)
    return data
