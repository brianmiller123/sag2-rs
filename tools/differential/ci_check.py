#!/usr/bin/env python3
"""Compare a built index against the committed differential golden.

This is the CI half of the differential harness: it runs **no reference
implementation**, imports none of the reference's dependencies (`jieba`,
`regex`, the `sag_rank` extension), and only compares the surfaces the golden
already recorded.  `export_golden.py` is the developer half that produced
those surfaces.

Flow:

1. Validate `golden/manifest.json`: every listed file must exist, match its
   recorded byte count and sha256, and `corpus_fingerprint` must be the sha256
   of `corpus.jsonl`.  A missing, extra or corrupt item is exit 3.
2. Build the corpus into a temporary index with
   `sag2-cli build --index-workers 4` (the manifest's pinned count).
3. Compare the build surface (`chunks`, `statistics`, `metadata.signature`,
   `match_query` expressions) with `compare.compare`.
4. Compare `sag2-bench dump` at each recorded limit with
   `compare_query.compare`, including the `#` header's parameters and the
   pruning decision (`limit >= 100`).
5. Compare `sag2-bench search-dump` at each recorded `max_hops` with
   `compare_judge.compare`, after asserting the corpus fingerprint premise.
6. Assert the documented rejection of empty/whitespace title/text rows (the
   one shape that cannot live in a corpus that must build).
7. Refuse a vacuous comparison: every content-bearing item must have compared
   content at least once, per the comparators' own coverage tables.

Exit status: `0` every compared item agrees; `1` at least one divergence (a
named item is printed); `3` the checker cannot proceed (missing/corrupt golden,
missing binary, a dump it cannot parse, a vacuous golden).

Usage:

    python3 tools/differential/ci_check.py --golden tools/differential/golden
"""

from __future__ import annotations

import argparse
import hashlib
import json
import sqlite3
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parents[1]

sys.path.insert(0, str(HERE))

import compare  # noqa: E402  - local modules after the path insert
import compare_judge  # noqa: E402
import compare_query  # noqa: E402
import judge_port  # noqa: E402
import port  # noqa: E402
import query_port  # noqa: E402
DEFAULT_GOLDEN = HERE / "golden"
DEFAULT_CLI = REPO_ROOT / "target" / "release" / "sag2-cli"
DEFAULT_BENCH = REPO_ROOT / "target" / "release" / "sag2-bench"

EXIT_OK = 0
EXIT_DIVERGENCE = 1
EXIT_GOLDEN = 3

REQUIRED_FILES = (
    "corpus.jsonl",
    "queries.tsv",
    "reference/build.json",
    "reference/query.json",
    "reference/judge.json",
)
MANIFEST = "manifest.json"
FORMAT = 1


class GoldenError(RuntimeError):
    """The golden is missing, corrupt or insufficient; the checker cannot run."""


# --------------------------------------------------------------------------
# Golden validation


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def read_json(path: Path, what: str):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError as error:
        raise GoldenError(f"the golden is missing {what}: {path}") from error
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as error:
        raise GoldenError(f"the golden's {what} is unreadable: {path}: {error}") from error


def load_manifest(root: Path) -> dict:
    manifest = read_json(root / MANIFEST, "manifest")
    if not isinstance(manifest, dict):
        raise GoldenError("the golden's manifest is not a JSON object")
    if manifest.get("format") != FORMAT:
        raise GoldenError(
            f"the golden's manifest format is {manifest.get('format')!r}, "
            f"this checker reads {FORMAT}"
        )
    for key in ("corpus_fingerprint", "parameters", "environment", "files", "rejections"):
        if key not in manifest:
            raise GoldenError(f"the golden's manifest is missing {key!r}")
    return manifest


def validate_files(root: Path, manifest: dict) -> dict[str, bytes]:
    entries = manifest["files"]
    if not isinstance(entries, list) or not entries:
        raise GoldenError("the golden's manifest lists no files")
    payloads: dict[str, bytes] = {}
    for entry in entries:
        if not isinstance(entry, dict) or not {"path", "bytes", "sha256"} <= set(entry):
            raise GoldenError(f"a manifest file entry is malformed: {entry!r}")
        name = entry["path"]
        if not isinstance(name, str) or Path(name).is_absolute() or ".." in Path(name).parts:
            raise GoldenError(f"a manifest file path escapes the golden: {name!r}")
        path = root / name
        try:
            data = path.read_bytes()
        except FileNotFoundError as error:
            raise GoldenError(f"the golden is missing the item {name}") from error
        except OSError as error:
            raise GoldenError(f"the golden item {name} is unreadable: {error}") from error
        if len(data) != entry["bytes"]:
            raise GoldenError(
                f"the golden item {name} is {len(data)} bytes, the manifest says "
                f"{entry['bytes']}"
            )
        actual = sha256(data)
        if actual != entry["sha256"]:
            raise GoldenError(
                f"the golden item {name} has sha256 {actual}, the manifest says "
                f"{entry['sha256']}"
            )
        payloads[name] = data
    missing = [name for name in REQUIRED_FILES if name not in payloads]
    if missing:
        raise GoldenError(f"the golden's manifest does not cover {missing}")
    return payloads


def parse_queries(data: bytes) -> list[tuple[str, str]]:
    rows: list[tuple[str, str]] = []
    seen: set[str] = set()
    for number, line in enumerate(data.decode("utf-8").splitlines(), start=1):
        if not line:
            continue
        fields = line.split("\t")
        if len(fields) != 2:
            raise GoldenError(f"queries.tsv line {number} is not `qid<TAB>query`: {line!r}")
        qid, query = fields[0].strip(), fields[1].strip()
        if not qid:
            raise GoldenError(f"queries.tsv line {number} has an empty qid")
        if qid in seen:
            raise GoldenError(f"queries.tsv line {number} repeats qid {qid!r}")
        seen.add(qid)
        rows.append((qid, query))
    if not rows:
        raise GoldenError("queries.tsv holds no query rows")
    return rows


def load_golden(root: Path) -> dict:
    manifest = load_manifest(root)
    payloads = validate_files(root, manifest)
    corpus = payloads["corpus.jsonl"]
    fingerprint = sha256(corpus)
    if manifest["corpus_fingerprint"] != fingerprint:
        raise GoldenError(
            "the golden's corpus_fingerprint does not match its corpus.jsonl: "
            f"{manifest['corpus_fingerprint']} != {fingerprint}"
        )

    queries = parse_queries(payloads["queries.tsv"])
    build = json.loads(payloads["reference/build.json"])
    query = json.loads(payloads["reference/query.json"])
    judge = json.loads(payloads["reference/judge.json"])

    parameters = manifest["parameters"]
    if parameters.get("index_workers") != 4:
        raise GoldenError(
            "the golden's pinned --index-workers is "
            f"{parameters.get('index_workers')!r}; this checker runs 4"
        )
    by_qid = dict(queries)
    result_qids = parameters.get("result_qids")
    if not isinstance(result_qids, list) or not result_qids:
        raise GoldenError("the manifest records no result-stage qids")
    unknown = [qid for qid in result_qids if qid not in by_qid]
    if unknown:
        raise GoldenError(f"the manifest's result qids are not in queries.tsv: {unknown}")
    limits = parameters.get("query_limits")
    if not isinstance(limits, list) or not limits:
        raise GoldenError("the manifest records no query limits")
    for limit in limits:
        if str(limit) not in query:
            raise GoldenError(f"reference/query.json is missing limit {limit}")
    hops = parameters.get("judge_max_hops")
    if not isinstance(hops, list) or not hops:
        raise GoldenError("the manifest records no judge hops")
    for hop in hops:
        if str(hop) not in judge.get("hops", {}):
            raise GoldenError(f"reference/judge.json is missing max_hops {hop}")
    if judge.get("corpus_fingerprint") != fingerprint:
        raise GoldenError(
            "reference/judge.json certifies another corpus: "
            f"{judge.get('corpus_fingerprint')} != {fingerprint}"
        )
    if not isinstance(judge.get("config"), dict):
        raise GoldenError("reference/judge.json has no pinned judge configuration")

    rejections = manifest["rejections"]
    if not isinstance(rejections, dict) or not isinstance(rejections.get("rows"), list):
        raise GoldenError("the manifest's rejection probes are malformed")
    if not rejections.get("message"):
        raise GoldenError("the manifest's rejection probes have no message")

    return {
        "root": root,
        "manifest": manifest,
        "corpus": corpus,
        "fingerprint": fingerprint,
        "queries": queries,
        "result_queries": [(qid, by_qid[qid]) for qid in result_qids],
        "query_path": root / "queries.tsv",
        "build": build,
        "query": query,
        "judge": judge,
        "parameters": parameters,
        "rejections": rejections,
    }


# --------------------------------------------------------------------------
# Port surfaces (separate functions so the mutation tests can inject one)


def build_index(cli: Path, corpus: Path, index: Path, workers: int):
    return port.run_build(cli, corpus, index, index_workers=workers)


def build_surface(cli: Path, index: Path, queries: list[str]) -> dict:
    return port.dump(cli, index, queries)


def query_surface(
    bench: Path, index: Path, queries: Path, limit: int, max_hops: int, texts: dict
) -> dict:
    return query_port.dump(bench, index, queries, limit, max_hops, texts)


def judge_surface(
    bench: Path, index: Path, queries: Path, max_hops: int, config: dict, texts: dict
) -> dict:
    return judge_port.dump(bench, index, queries, max_hops, config, texts)


# --------------------------------------------------------------------------
# Comparison


def _display(value) -> str:
    text = repr(value)
    return text if len(text) <= 200 else f"{text[:200]}... ({len(text)} chars)"


def report(divergence: dict, side: str = "DIVERGENCE") -> None:
    location = divergence.get("context", "")
    query = divergence.get("query", "")
    suffix = f" [{query}]" if query else ""
    if location:
        suffix += f" ({location})"
    print(
        f"{side} {divergence['item']}{suffix}: golden={_display(divergence.get('expected'))} "
        f"port={_display(divergence.get('actual'))}"
    )


def sqlite_tables(path: Path) -> list[str]:
    if not path.exists():
        return []
    try:
        db = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    except sqlite3.Error:
        return []
    try:
        return [
            row[0]
            for row in db.execute("SELECT name FROM sqlite_master WHERE type='table'")
        ]
    finally:
        db.close()


def check_rejections(golden: dict, cli: Path, work: Path) -> list[dict]:
    """The documented rejection of empty/whitespace title and text.

    These rows cannot sit in `corpus.jsonl` (a corpus that must build), so the
    shape is carried here: exit 3, the `BuildError::EmptyDocument` message, and
    no `chunks` table.  A panic (101) or a usage error (2) is not a rejection.
    """
    workers = golden["parameters"]["index_workers"]
    message = golden["rejections"]["message"]
    divergences = []
    for position, probe in enumerate(golden["rejections"]["rows"]):
        name = probe["name"]
        corpus = work / f"reject-{position}.jsonl"
        corpus.write_text(
            json.dumps(probe["row"], ensure_ascii=False, separators=(",", ":")) + "\n",
            encoding="utf-8",
        )
        index = work / f"reject-{position}.sqlite"
        completed = build_index(cli, corpus, index, workers)
        tables = sqlite_tables(index)
        accepted = (
            completed.returncode == 0
            or message not in (completed.stderr or completed.stdout)
            or "chunks" in tables
        )
        if accepted:
            divergences.append(
                {
                    "item": f"build.rejection.{name}",
                    "query": "",
                    "context": "",
                    "expected": f"exit 3 with {message!r}, no chunks table",
                    "actual": (
                        f"exit {completed.returncode}: "
                        f"{(completed.stderr or completed.stdout).strip()!r} "
                        f"(tables: {tables or 'none'})"
                    ),
                }
            )
    return divergences


def check(golden: dict, cli: Path, bench: Path, work: Path) -> int:
    divergences: list[dict] = []
    recorded: list[dict] = []

    corpus = work / "corpus.jsonl"
    corpus.write_bytes(golden["corpus"])
    index = work / "index.sqlite"
    completed = build_index(cli, corpus, index, golden["parameters"]["index_workers"])
    if completed.returncode != 0:
        print(
            "DIVERGENCE build.exit: golden=exit 0 "
            f"port=exit {completed.returncode}: "
            f"{(completed.stderr or completed.stdout).strip()!r}"
        )
        print("differential-golden: FAIL - the port could not build the golden corpus")
        return EXIT_DIVERGENCE

    # Stage 1: build surface (chunks, statistics, signature, expressions).
    build_queries = list(golden["build"].get("match_query", {}))
    surface = build_surface(cli, index, build_queries)
    divergences.extend(compare.compare(golden["build"], surface))

    # Stage 2: query results at every recorded limit.  The result stages replay
    # the manifest's subset: the quote/`NEAR`/`*` shapes are expression checks
    # (the reference's expansion retrieval rejects them), and the combining and
    # alias shapes tie on expansion score, where the reference's absent `pyuca`
    # orders by code point.  Both remain in `queries.tsv` and the build stage.
    texts = dict(golden["queries"])
    result_path = work / "queries.tsv"
    result_path.write_text(
        "".join(f"{qid}\t{query}\n" for qid, query in golden["result_queries"]),
        encoding="utf-8",
    )
    query_coverage = compare_query.Coverage()
    for limit in golden["parameters"]["query_limits"]:
        entry = golden["query"][str(limit)]
        environment = entry["environment"]
        port_surface = query_surface(
            bench,
            index,
            result_path,
            limit,
            golden["parameters"]["query_max_hops"],
            texts,
        )
        compared, coverage = compare_query.compare(
            entry["queries"], port_surface["queries"], environment.get("collator")
        )
        parameters = compare_query.compare_parameters(
            port_surface["meta"],
            environment,
            limit,
            golden["parameters"]["query_max_hops"],
        )
        port_side, reference_side = compare_query.split_reference_side(
            compared + parameters
        )
        divergences.extend(port_side)
        recorded.extend(reference_side)
        query_coverage.merge(coverage)
    missing = query_coverage.missing()
    if missing:
        raise GoldenError(
            "the query comparison is vacuous; these items never saw content: "
            + ", ".join(f"{item} ({count} empty)" for item, count in sorted(missing.items()))
        )

    # Stage 3: judge loop at every recorded max_hops.
    judge_config = golden["judge"]["config"]
    judge_coverage = compare_judge.Coverage()
    for hop in golden["parameters"]["judge_max_hops"]:
        entry = golden["judge"]["hops"][str(hop)]
        port_surface = judge_surface(
            bench,
            index,
            result_path,
            hop,
            judge_config,
            texts,
        )
        header = {"judge": "parity", "max_hops": hop, **judge_config}
        premises = compare_judge.compare_parameters(port_surface["meta"], header)
        premises += compare_judge.fingerprint_divergences(
            golden["fingerprint"], port_surface["meta"].get("corpus_fingerprint"), "port"
        )
        if premises:
            divergences.extend(premises)
            continue
        compared, coverage = compare_judge.compare(
            entry["queries"], port_surface["queries"], entry["environment"].get("collator")
        )
        port_side, reference_side = compare_query.split_reference_side(compared)
        divergences.extend(port_side)
        recorded.extend(reference_side)
        judge_coverage.merge(coverage)
    hops = golden["parameters"]["judge_max_hops"]
    exempt = set()
    if not any(hop > 0 for hop in hops):
        exempt = {
            compare_judge.retrieval_item("terms"),
            compare_judge.retrieval_item("term_scores"),
            compare_judge.retrieval_item("expansion_queries"),
            compare_judge.judge_item("evidence_ids"),
        }
    if not any(hop >= 2 for hop in hops):
        exempt.add(compare_judge.EVIDENCE_RECORDS)
    missing = judge_coverage.missing(exempt)
    if missing:
        raise GoldenError(
            "the judge comparison is vacuous; these items never saw content: "
            + ", ".join(f"{item} ({count} empty)" for item, count in sorted(missing.items()))
        )

    # Stage 4: the rejection shapes that cannot be part of a buildable corpus.
    divergences.extend(check_rejections(golden, cli, work))

    for divergence in recorded:
        report(divergence, side="REFERENCE-SIDE")
    for divergence in divergences:
        report(divergence)

    if divergences:
        print(
            f"differential-golden: FAIL - {len(divergences)} port-side "
            f"divergence(s); {len(recorded)} reference-side record(s)"
        )
        return EXIT_DIVERGENCE
    print(
        f"differential-golden: OK - build, {len(golden['parameters']['query_limits'])} "
        f"query limit(s), {len(hops)} judge hop(s), "
        f"{len(golden['rejections']['rows'])} rejection probe(s); "
        f"{len(recorded)} recorded reference-side item(s)"
    )
    return EXIT_OK


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--golden", type=Path, default=DEFAULT_GOLDEN)
    parser.add_argument("--cli", type=Path, default=DEFAULT_CLI)
    parser.add_argument("--bench", type=Path, default=DEFAULT_BENCH)
    parser.add_argument("--keep", action="store_true", help="keep the temporary index")
    args = parser.parse_args(argv)

    try:
        golden = load_golden(args.golden)
    except GoldenError as error:
        print(f"differential-golden: GOLDEN: {error}", file=sys.stderr)
        return EXIT_GOLDEN

    for path, label in ((args.cli, "sag2-cli"), (args.bench, "sag2-bench")):
        if not path.is_file():
            print(
                f"differential-golden: {label} is missing at {path}; build it "
                f"with `cargo build --release -p {label}`",
                file=sys.stderr,
            )
            return EXIT_GOLDEN

    work = Path(tempfile.mkdtemp(prefix="sag2-differential-golden-"))
    try:
        return check(golden, args.cli, args.bench, work)
    except GoldenError as error:
        print(f"differential-golden: GOLDEN: {error}", file=sys.stderr)
        return EXIT_GOLDEN
    except (judge_port.PortError, query_port.PortError) as error:
        print(f"differential-golden: DUMP: {error}", file=sys.stderr)
        return EXIT_GOLDEN
    except (OSError, sqlite3.Error, ValueError, KeyError, TypeError) as error:
        print(
            f"differential-golden: HARNESS: {type(error).__name__}: {error}",
            file=sys.stderr,
        )
        return EXIT_GOLDEN
    finally:
        if not args.keep:
            import shutil

            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
