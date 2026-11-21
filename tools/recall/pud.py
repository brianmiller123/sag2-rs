#!/usr/bin/env python3
"""PUD recall harness: conllu -> corpus/qrels -> `sag2-bench` -> R@k per language.

The protocol is the one in `SAG2-多语言召回优化调研.md` §4/附录:

* the first 400 sentences of each treebank test file become one document each
  (`# text` is the document text);
* 120 content-word forms (UPOS in ``NOUN/PROPN/VERB/ADJ/ADV``, at least four
  characters) are drawn from those documents with a fixed seed, without
  repeats;
* a document is relevant to a query when any of its tokens carries the query
  form's lemma (both sides ``str.lower()``-ed), so one lemma covers every
  inflection (`Москва`/`Москве`) and one form covers every document it occurs
  in;
* R@1/R@5/R@10 and MRR@10 are computed per language on the **retrieval-only**
  ranking.

Document ids are the index's ``document_id``: ``sag2-index`` assigns
``corpus position + 1`` (``build.rs``), so the first row is id 1, not 0.

``sag2-bench recall`` scores two lists: ``baseline`` (hop-0 BM25 before any
judge) and ``fused`` (after ``RankJudge`` and the DPP reorder).  This harness
reads only ``baseline``; ``fused`` R@5 is printed as a diagnostic to make the
reordering visible.  ``fused`` and ``baseline`` rank the same top-10 set, so
fused R@10 is always equal to baseline R@10; the diagnostic therefore uses R@5,
where DPP can move a hit across the boundary.

Exit codes: 0 success, 2 usage error, 3 data or tool failure.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
LOCK_PATH = Path(__file__).with_name("data.lock")

CONTENT_UPOS = ("ADJ", "ADV", "NOUN", "PROPN", "VERB")
DEFAULT_DOCS = 400
DEFAULT_QUERIES = 120
DEFAULT_SEED = 20261121
CANDIDATE_K = 100
CUTOFFS = (1, 5, 10)
METRIC_CUTOFF = 10
# `sag2-index` writes `document_id = prepared.position + 1`.
DOCUMENT_ID_BASE = 1
MIN_QUERY_CHARACTERS = 4

QRELS_HEADER = (
    "# document_id = sag2-index corpus position + 1 (1-based); "
    "rows: qid<TAB>query<TAB>document_id[,document_id...]<TAB>lang\n"
)


class PudError(Exception):
    """A data or tool failure that exits 3."""


class DataError(PudError):
    """Every verification problem found; reported together, not one at a time."""

    def __init__(self, problems: list[str]) -> None:
        self.problems = list(problems)
        super().__init__("\n".join(self.problems))


@dataclass(frozen=True)
class Token:
    form: str
    lemma: str
    upos: str


@dataclass(frozen=True)
class Sentence:
    sent_id: str
    text: str
    tokens: tuple[Token, ...]


@dataclass(frozen=True)
class LanguageSource:
    lang: str
    treebank: str
    file: str
    url: str
    sha256: str
    conllu_path: Path
    sentences: tuple[Sentence, ...]
    sent_id_count: int


@dataclass(frozen=True)
class Generated:
    lang: str
    corpus: str
    qrels: str
    queries: str
    documents: int
    eligible_forms: int
    query_count: int


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def write_text(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="\n") as handle:
        handle.write(text)


def parse_conllu(path: Path) -> tuple[list[Sentence], int]:
    """Parse every sentence block and count ``# sent_id`` lines."""
    sentences: list[Sentence] = []
    sent_id_count = 0
    tokens: list[Token] = []
    text_value: str | None = None
    sent_id: str | None = None
    block_line = 0

    def flush() -> None:
        nonlocal tokens, text_value, sent_id
        if tokens:
            if text_value is None:
                raise PudError(
                    f"{path}: sentence at line {block_line} "
                    f"({sent_id or 'no sent_id'}) has no `# text = ` line"
                )
            if not text_value:
                raise PudError(
                    f"{path}: sentence at line {block_line} "
                    f"({sent_id or 'no sent_id'}) has an empty `# text = ` value"
                )
            sentences.append(
                Sentence(sent_id=sent_id or "", text=text_value, tokens=tuple(tokens))
            )
        tokens = []
        text_value = None
        sent_id = None

    try:
        with path.open(encoding="utf-8") as handle:
            for number, raw in enumerate(handle, 1):
                line = raw.rstrip("\n").rstrip("\r")
                if not line.strip():
                    flush()
                    continue
                if line.startswith("#"):
                    if line.startswith("# text = "):
                        text_value = line[len("# text = ") :]
                    elif line.startswith("# sent_id = "):
                        sent_id_count += 1
                        sent_id = line[len("# sent_id = ") :]
                    continue
                if not tokens:
                    block_line = number
                columns = line.split("\t")
                if len(columns) < 10:
                    raise PudError(
                        f"{path}:{number}: a token line needs 10 tab-separated "
                        f"columns (found {len(columns)})"
                    )
                token_id = columns[0]
                if "-" in token_id or "." in token_id:
                    continue
                tokens.append(Token(form=columns[1], lemma=columns[2], upos=columns[3]))
            flush()
    except OSError as error:
        raise PudError(f"{path}: cannot be read: {error}") from error
    except UnicodeDecodeError as error:
        raise PudError(f"{path}: not valid UTF-8: {error}") from error
    return sentences, sent_id_count


def load_lock(path: Path = LOCK_PATH) -> list[dict]:
    """Load and validate `data.lock`; a malformed lock is a data failure."""
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except OSError as error:
        raise DataError([f"cannot read {path}: {error}"]) from error
    except json.JSONDecodeError as error:
        raise DataError([f"{path}: invalid JSON: {error}"]) from error
    if document.get("schema") != 1:
        raise DataError([f"{path}: unsupported schema {document.get('schema')!r} (expected 1)"])
    entries = document.get("entries")
    if not isinstance(entries, list) or not entries:
        raise DataError([f"{path}: \"entries\" must be a non-empty list"])
    problems: list[str] = []
    seen_langs: set[str] = set()
    seen_files: set[str] = set()
    for position, entry in enumerate(entries):
        label = entry.get("lang", f"entry {position}") if isinstance(entry, dict) else f"entry {position}"
        if not isinstance(entry, dict):
            problems.append(f"{label}: an entry must be an object")
            continue
        for field in ("lang", "treebank", "file", "url"):
            if not isinstance(entry.get(field), str) or not entry[field]:
                problems.append(f"{label}: missing or empty {field!r}")
        pin = entry.get("pin")
        digest = entry.get("sha256")
        if pin == "missing":
            if digest is not None:
                problems.append(
                    f"{label}: pin is \"missing\" but sha256 is set; use pin \"pinned\""
                )
        elif pin == "pinned":
            if not isinstance(digest, str) or len(digest) != 64 or any(
                character not in "0123456789abcdef" for character in digest
            ):
                problems.append(f"{label}: pin is \"pinned\" and sha256 must be 64 lowercase hex digits")
        else:
            problems.append(f"{label}: pin must be \"missing\" or \"pinned\" (got {pin!r})")
        if isinstance(entry.get("lang"), str):
            if entry["lang"] in seen_langs:
                problems.append(f"{label}: duplicate lang")
            seen_langs.add(entry["lang"])
        if isinstance(entry.get("file"), str):
            if entry["file"] in seen_files:
                problems.append(f"{label}: duplicate file")
            seen_files.add(entry["file"])
    if problems:
        raise DataError(problems)
    return entries


def select_entries(entries: list[dict], langs: str | None) -> list[dict]:
    if not langs:
        return entries
    wanted = [item.strip() for item in langs.split(",") if item.strip()]
    known = {entry["lang"]: entry for entry in entries}
    unknown = [lang for lang in wanted if lang not in known]
    if unknown:
        raise PudError(
            f"--langs: unknown language(s) {unknown}; data.lock has {sorted(known)}"
        )
    return [entry for entry in entries if entry["lang"] in wanted]


def _expectation(entry: dict) -> str:
    if entry["sha256"] is None:
        return 'unpinned (data.lock pin = "missing")'
    return entry["sha256"]


def verify_data(data_dir: Path, entries: list[dict], docs: int = DEFAULT_DOCS) -> list[LanguageSource]:
    """Fail closed unless every entry is present, pinned, matching and long enough."""
    problems: list[str] = []
    sources: list[LanguageSource] = []
    for entry in entries:
        label = f"[{entry['lang']}] {entry['treebank']}"
        path = data_dir / entry["file"]
        if not path.is_file():
            problems.append(
                f"{label}: {entry['file']} is missing under {data_dir}\n"
                f"    expected file: {entry['file']}\n"
                f"    pinned sha256: {_expectation(entry)}\n"
                f"    upstream: {entry['url']}"
            )
            continue
        try:
            actual = sha256_file(path)
        except OSError as error:
            problems.append(
                f"{label}: {entry['file']} cannot be read: {error}\n"
                f"    upstream: {entry['url']}"
            )
            continue
        if entry["sha256"] is None:
            problems.append(
                f"{label}: {entry['file']} is present but data.lock pins no sha256\n"
                f"    actual sha256: {actual}\n"
                f"    upstream: {entry['url']}\n"
                f'    fix: verify the download against the release, then set '
                f'"sha256": "{actual}", "pin": "pinned"'
            )
            continue
        if actual != entry["sha256"]:
            problems.append(
                f"{label}: {entry['file']} sha256 mismatch\n"
                f"    expected: {entry['sha256']}\n"
                f"    actual:   {actual}\n"
                f"    upstream: {entry['url']}"
            )
            continue
        try:
            sentences, sent_id_count = parse_conllu(path)
        except PudError as error:
            problems.append(f"{label}: {entry['file']} cannot be parsed: {error}")
            continue
        if sent_id_count < docs:
            problems.append(
                f"{label}: {entry['file']} has {sent_id_count} \"# sent_id\" lines, "
                f"need at least {docs}\n"
                f"    upstream: {entry['url']}"
            )
            continue
        if len(sentences) < docs:
            problems.append(
                f"{label}: {entry['file']} has {len(sentences)} sentence blocks with "
                f"`# text`, need at least {docs}\n"
                f"    upstream: {entry['url']}"
            )
            continue
        sources.append(
            LanguageSource(
                lang=entry["lang"],
                treebank=entry["treebank"],
                file=entry["file"],
                url=entry["url"],
                sha256=entry["sha256"],
                conllu_path=path,
                sentences=tuple(sentences),
                sent_id_count=sent_id_count,
            )
        )
    if problems:
        raise DataError(problems)
    return sources


def sample_words(words: list[str], count: int, seed: int) -> list[str]:
    """First `count` entries of a deterministic Fisher-Yates shuffle.

    `getrandbits` is the stable primitive: its stream does not depend on
    CPython's `random.sample` implementation history.  Asking for at least the
    whole list returns the sorted input unchanged, which keeps small fixtures
    hand-checkable.
    """
    if count >= len(words):
        return list(words)
    items = list(words)
    engine = random.Random(seed)

    def below(bound: int) -> int:
        if bound <= 1:
            return 0
        bits = bound.bit_length()
        while True:
            value = engine.getrandbits(bits)
            if value < bound:
                return value

    for index in range(count):
        swap = index + below(len(items) - index)
        items[index], items[swap] = items[swap], items[index]
    return items[:count]


def generate_language(
    lang: str,
    sentences: list[Sentence] | tuple[Sentence, ...],
    *,
    docs: int = DEFAULT_DOCS,
    n_queries: int = DEFAULT_QUERIES,
    seed: int = DEFAULT_SEED,
    allow_fewer_queries: bool = False,
) -> Generated:
    """Build the corpus, qrels and query set for one language.

    A shortfall (fewer eligible forms than requested queries) is a protocol
    violation and fails closed unless `allow_fewer_queries` is set; that flag is
    the explicit non-protocol opt-in used by the synthetic fixtures.
    """
    docs_used = list(sentences)[:docs]
    if not docs_used:
        raise PudError(f"{lang}: no sentences to generate from")
    document_lemmas: list[set[str]] = []
    lemma_by_form: dict[str, set[str]] = {}
    forms: set[str] = set()
    for sentence in docs_used:
        lemmas: set[str] = set()
        for token in sentence.tokens:
            lemma = token.lemma.lower()
            if not lemma or lemma == "_":
                continue
            lemmas.add(lemma)
            if token.upos in CONTENT_UPOS and len(token.form) >= MIN_QUERY_CHARACTERS:
                form = token.form.lower()
                if form:
                    forms.add(form)
                    lemma_by_form.setdefault(form, set()).add(lemma)
        document_lemmas.append(lemmas)
    eligible = sorted(forms)
    if not eligible:
        raise PudError(
            f"{lang}: no query form (UPOS in {list(CONTENT_UPOS)}, "
            f">= {MIN_QUERY_CHARACTERS} characters) in the first {len(docs_used)} sentences"
        )
    if len(eligible) < n_queries and not allow_fewer_queries:
        raise PudError(
            f"{lang}: only {len(eligible)} eligible query forms but {n_queries} "
            f"queries requested; refusing to shrink the query set. "
            f"Pass --allow-fewer-queries for a non-protocol smoke run."
        )
    selected = sample_words(eligible, n_queries, seed)

    corpus_lines: list[str] = []
    for position, sentence in enumerate(docs_used):
        title = f"{lang}-{position:04d}"
        corpus_lines.append(
            '{"title":' + json.dumps(title, ensure_ascii=False)
            + ',"text":' + json.dumps(sentence.text, ensure_ascii=False) + "}"
        )
    query_lines: list[str] = []
    qrels_lines: list[str] = []
    for form in selected:
        lemmas = lemma_by_form.get(form)
        if not lemmas:
            continue
        relevant = [
            str(position + DOCUMENT_ID_BASE)
            for position, document in enumerate(document_lemmas)
            if document & lemmas
        ]
        if not relevant:
            continue
        qid = f"{lang}:{len(qrels_lines):03d}"
        query_lines.append(f"{qid}\t{form}")
        qrels_lines.append(f"{qid}\t{form}\t{','.join(relevant)}\t{lang}")

    return Generated(
        lang=lang,
        corpus="".join(line + "\n" for line in corpus_lines),
        qrels=QRELS_HEADER + "".join(line + "\n" for line in qrels_lines),
        queries="".join(line + "\n" for line in query_lines),
        documents=len(docs_used),
        eligible_forms=len(eligible),
        query_count=len(qrels_lines),
    )


def build_provenance(
    sources: list[LanguageSource],
    generated: list[Generated],
    *,
    docs: int,
    n_queries: int,
    seed: int,
    synthetic: bool,
    allow_fewer_queries: bool = False,
) -> dict:
    """Deterministic provenance: no timestamps, no absolute paths, no latency."""
    languages = []
    for source, output in zip(sources, generated):
        languages.append(
            {
                "lang": source.lang,
                "treebank": source.treebank,
                "conllu": {
                    "file": source.file,
                    "url": source.url,
                    "sha256": source.sha256,
                    "sent_ids": source.sent_id_count,
                    "sentences_used": output.documents,
                },
                "eligible_forms": output.eligible_forms,
                "queries": output.query_count,
                "corpus": {
                    "path": f"corpus/{source.lang}.jsonl",
                    "sha256": sha256_bytes(output.corpus.encode("utf-8")),
                    "rows": output.documents,
                },
                "qrels": {
                    "path": f"qrels/{source.lang}.tsv",
                    "sha256": sha256_bytes(output.qrels.encode("utf-8")),
                    "rows": output.query_count,
                },
                "query_set": {
                    "path": f"queries/{source.lang}.tsv",
                    "sha256": sha256_bytes(output.queries.encode("utf-8")),
                    "rows": output.query_count,
                },
            }
        )
    return {
        "schema": 1,
        "tool": "tools/recall/pud.py",
        "synthetic": synthetic,
        "protocol": {
            "documents_per_language": docs,
            "queries_per_language": n_queries,
            "min_query_characters": MIN_QUERY_CHARACTERS,
            "content_upos": sorted(CONTENT_UPOS),
            "query_normalization": "str.lower()",
            "relevance": "any token lemma equal to the query form's lemma after str.lower()",
            "seed": seed,
            "candidate_k": CANDIDATE_K,
            "allow_fewer_queries": allow_fewer_queries,
            "document_id": "sag2-index corpus position + 1 (1-based)",
            "metric_source": "sag2-bench recall `baseline` row (hop-0 BM25 before RankJudge/DPP)",
        },
        "languages": languages,
    }


def resolve_bench(explicit: str | None = None) -> Path:
    candidates = [
        explicit,
        os.environ.get("SAG2_BENCH"),
        str(REPO_ROOT / "target" / "debug" / "sag2-bench"),
        str(REPO_ROOT / "target" / "release" / "sag2-bench"),
    ]
    for candidate in candidates:
        if candidate and Path(candidate).is_file():
            return Path(candidate)
    raise PudError(
        "sag2-bench binary not found; build it with `cargo build -p sag2-bench` "
        "or pass --bench <path>"
    )


def run_tool(command: list[str], label: str) -> str:
    try:
        completed = subprocess.run(
            command, check=False, capture_output=True, text=True, encoding="utf-8"
        )
    except OSError as error:
        raise PudError(f"{label} could not start: {error}") from error
    if completed.returncode != 0:
        detail = (completed.stderr or completed.stdout).strip()
        raise PudError(
            f"{label} failed (exit {completed.returncode}): {' '.join(command)}\n{detail}"
        )
    return completed.stdout


def parse_recall_tsv(text: str) -> dict[tuple[str, str], dict[str, float]]:
    """Map (scope, ranked) to the metric columns of one `sag2-bench recall` run."""
    header: list[str] | None = None
    table: dict[tuple[str, str], dict[str, float]] = {}
    for line in text.splitlines():
        if not line or line.startswith("#"):
            continue
        columns = line.split("\t")
        if header is None:
            header = columns
            continue
        values = dict(zip(header, columns))
        key = (values["scope"], values["ranked"])
        table[key] = {
            name: float(values[name])
            for name in header
            if name not in ("scope", "ranked", "n")
        }
    if header is None:
        raise PudError("sag2-bench recall printed no table")
    return table


def retrieval_metrics(table: dict[tuple[str, str], dict[str, float]], lang: str) -> dict[str, float]:
    """The baseline (pre-judge) metrics; never the fused/DPP-reordered row."""
    key = (lang, "baseline")
    if key not in table:
        raise PudError(f"sag2-bench recall printed no baseline row for language {lang!r}")
    return table[key]


def parse_query_tsv(text: str) -> dict[str, float]:
    """The `mean` row plus `# qps` of one `sag2-bench query` run."""
    header: list[str] | None = None
    mean: dict[str, float] | None = None
    qps = 0.0
    for line in text.splitlines():
        if line.startswith("# qps: "):
            qps = float(line[len("# qps: ") :])
            continue
        if not line or line.startswith("#"):
            continue
        columns = line.split("\t")
        if header is None:
            header = columns
            continue
        values = dict(zip(header, columns))
        if values["qid"] == "mean":
            mean = {
                name: float(values[name])
                for name in ("p50_ms", "p95_ms", "retrieval_count")
            }
    if mean is None:
        raise PudError("sag2-bench query printed no mean row")
    mean["qps"] = qps
    return mean


def measure(
    source: LanguageSource,
    generated: Generated,
    out_dir: Path,
    bench: Path,
) -> dict:
    build_dir = out_dir / "build" / source.lang
    run_tool(
        [
            str(bench),
            "build",
            "--input",
            str(out_dir / "corpus" / f"{source.lang}.jsonl"),
            "--output",
            str(build_dir),
            "--repeat",
            "1",
            "--keep",
            "--index-workers",
            "1",
        ],
        f"build [{source.lang}]",
    )
    index = build_dir / "index" / "index.sqlite"
    if not index.is_file():
        raise PudError(f"build [{source.lang}] left no index at {index}")
    recall = parse_recall_tsv(
        run_tool(
            [
                str(bench),
                "recall",
                "--index",
                str(index),
                "--qrels",
                str(out_dir / "qrels" / f"{source.lang}.tsv"),
                "--k",
                ",".join(str(cutoff) for cutoff in CUTOFFS),
                "--max-hops",
                "0",
                "--format",
                "tsv",
            ],
            f"recall [{source.lang}]",
        )
    )
    metrics = retrieval_metrics(recall, source.lang)
    fused = recall.get((source.lang, "fused"), {})
    stats = parse_query_tsv(
        run_tool(
            [
                str(bench),
                "query",
                "--index",
                str(index),
                "--queries",
                str(out_dir / "queries" / f"{source.lang}.tsv"),
                "--candidate-k",
                str(CANDIDATE_K),
                "--max-hops",
                "0",
                "--repeat",
                "1",
                "--format",
                "tsv",
            ],
            f"query [{source.lang}]",
        )
    )
    return {
        "lang": source.lang,
        "treebank": source.treebank,
        "queries": generated.query_count,
        "R@1": metrics["R@1"],
        "R@5": metrics["R@5"],
        "R@10": metrics[f"R@{METRIC_CUTOFF}"],
        "MRR@10": metrics[f"MRR@{METRIC_CUTOFF}"],
        "fused_R@5": fused.get("R@5"),
        "pool": stats["retrieval_count"],
        "p50_ms": stats["p50_ms"],
        "p95_ms": stats["p95_ms"],
        "qps": stats["qps"],
    }


def evaluate(
    sources: list[LanguageSource],
    out_dir: Path,
    *,
    docs: int = DEFAULT_DOCS,
    n_queries: int = DEFAULT_QUERIES,
    seed: int = DEFAULT_SEED,
    bench: Path | None = None,
    synthetic: bool = False,
    allow_fewer_queries: bool = False,
) -> tuple[list[dict], dict]:
    """Generate every artifact, then (when `bench` is given) measure it."""
    generated = []
    for source in sources:
        output = generate_language(
            source.lang,
            source.sentences,
            docs=docs,
            n_queries=n_queries,
            seed=seed,
            allow_fewer_queries=allow_fewer_queries,
        )
        write_text(out_dir / "corpus" / f"{source.lang}.jsonl", output.corpus)
        write_text(out_dir / "qrels" / f"{source.lang}.tsv", output.qrels)
        write_text(out_dir / "queries" / f"{source.lang}.tsv", output.queries)
        generated.append(output)
    provenance = build_provenance(
        sources,
        generated,
        docs=docs,
        n_queries=n_queries,
        seed=seed,
        synthetic=synthetic,
        allow_fewer_queries=allow_fewer_queries,
    )
    write_text(
        out_dir / "provenance.json",
        json.dumps(provenance, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
    )
    results: list[dict] = []
    for source, output in zip(sources, generated):
        if bench is None:
            results.append(
                {
                    "lang": source.lang,
                    "treebank": source.treebank,
                    "queries": output.query_count,
                    "R@1": None,
                    "R@5": None,
                    "R@10": None,
                    "MRR@10": None,
                    "fused_R@5": None,
                    "pool": None,
                    "p50_ms": None,
                    "p95_ms": None,
                    "qps": None,
                }
            )
        else:
            results.append(measure(source, output, out_dir, bench))
    return results, provenance


def _percent(value: float | None) -> str:
    return "-" if value is None else f"{value * 100:.1f}%"


def _number(value: float | None, digits: int = 2) -> str:
    return "-" if value is None else f"{value:.{digits}f}"


def render_markdown(
    results: list[dict],
    provenance: dict,
    *,
    synthetic: bool,
    bench: Path | None,
) -> str:
    protocol = provenance["protocol"]
    lines = ["# PUD recall (retrieval-only)", ""]
    if synthetic:
        lines += [
            "> **SYNTHETIC FIXTURE** - these numbers come from generated conllu, "
            "not from UD data. They validate the harness, not multilingual recall.",
            "",
        ]
    lines += [
        f"- languages: {len(results)}",
        f"- documents per language: {protocol['documents_per_language']}",
        f"- queries per language: up to {protocol['queries_per_language']} "
        f"(seed {protocol['seed']})",
        f"- cutoffs: R@{CUTOFFS[0]}, R@{CUTOFFS[1]}, R@{CUTOFFS[2]}, MRR@{METRIC_CUTOFF}",
        f"- metric source: {protocol['metric_source']}",
        f"- profile: sag2-zh-v1; query_mode: lexical; max_hops: 0; "
        f"candidate_k: {protocol['candidate_k']}",
        f"- sag2-bench: {bench if bench is not None else '(not run: generation only)'}",
        "",
        "| lang | treebank | queries | R@1 | R@5 | R@10 | MRR@10 | pool | p50 ms | p95 ms | fused R@5 (diagnostic) |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for row in results:
        lines.append(
            "| {lang} | {treebank} | {queries} | {r1} | {r5} | {r10} | {mrr} | "
            "{pool} | {p50} | {p95} | {fused} |".format(
                lang=row["lang"],
                treebank=row["treebank"],
                queries=row["queries"],
                r1=_percent(row["R@1"]),
                r5=_percent(row["R@5"]),
                r10=_percent(row["R@10"]),
                mrr=_number(row["MRR@10"], 4),
                pool=_number(row["pool"], 1),
                p50=_number(row["p50_ms"]),
                p95=_number(row["p95_ms"]),
                fused=_percent(row["fused_R@5"]),
            )
        )
    measured = [row for row in results if row["R@10"] is not None]
    if measured:
        def average(key: str) -> float:
            return sum(row[key] for row in measured) / len(measured)

        lines.append(
            "| macro | - | - | {r1} | {r5} | {r10} | {mrr} | {pool} | {p50} | {p95} | {fused} |".format(
                r1=_percent(average("R@1")),
                r5=_percent(average("R@5")),
                r10=_percent(average("R@10")),
                mrr=_number(average("MRR@10"), 4),
                pool=_number(average("pool"), 1),
                p50=_number(average("p50_ms")),
                p95=_number(average("p95_ms")),
                fused=_percent(average("fused_R@5")),
            )
        )
        lines += [
            "",
            "R@k/MRR come from the `baseline` row (hop-0 BM25 before `RankJudge` and "
            "DPP). `fused R@5` is the judge-reordered list at the cutoff DPP can cross; "
            "it is printed only to show it is not the reported metric. The fused and "
            "baseline rows rank the same top-10 set (`rank_dpp` permutes only that "
            "head), so fused R@10 is always identical to baseline R@10.",
        ]
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="pud.py",
        description="Build PUD corpora/qrels and measure retrieval-only R@k per language.",
        allow_abbrev=False,
    )
    parser.add_argument("--data", required=True, help="directory holding the 13 locked conllu files")
    parser.add_argument("--out", required=True, help="output directory (corpus, qrels, queries, build, provenance.json)")
    parser.add_argument("--bench", help="sag2-bench binary (default: $SAG2_BENCH, then target/debug, target/release)")
    parser.add_argument("--seed", type=int, default=DEFAULT_SEED, help=f"query sampling seed (default {DEFAULT_SEED})")
    parser.add_argument("--docs", type=int, default=DEFAULT_DOCS, help=f"documents per language (default {DEFAULT_DOCS})")
    parser.add_argument("--queries", type=int, default=DEFAULT_QUERIES, help=f"queries per language (default {DEFAULT_QUERIES})")
    parser.add_argument("--langs", help="comma-separated subset of the lock's languages (default: all)")
    parser.add_argument(
        "--allow-fewer-queries",
        action="store_true",
        help="emit fewer queries when a corpus has too few eligible forms "
        "(non-protocol smoke run; the default refuses)",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        if args.docs < 1:
            raise PudError("--docs must be at least 1")
        if args.queries < 1:
            raise PudError("--queries must be at least 1")
        entries = select_entries(load_lock(), args.langs)
        sources = verify_data(Path(args.data), entries, docs=args.docs)
        bench = resolve_bench(args.bench)
        results, provenance = evaluate(
            sources,
            Path(args.out),
            docs=args.docs,
            n_queries=args.queries,
            seed=args.seed,
            bench=bench,
            synthetic=False,
            allow_fewer_queries=args.allow_fewer_queries,
        )
    except DataError as error:
        print(
            f"pud: data verification failed ({len(error.problems)} problem(s)):",
            file=sys.stderr,
        )
        for problem in error.problems:
            print(f"  {problem}", file=sys.stderr)
        return 3
    except PudError as error:
        print(f"pud: {error}", file=sys.stderr)
        return 3
    print(render_markdown(results, provenance, synthetic=False, bench=bench))
    print()
    print(f"provenance: {Path(args.out) / 'provenance.json'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
