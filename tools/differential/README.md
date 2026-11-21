# Differential harness: `sag2-cli` against `sag2.py`

Seeded, deterministic comparison of the Rust port against the Python reference
(`plans/b2n-differential-fuzz.md`).  For every seed it generates an adversarial
JSONL corpus (`corpora.py`), builds it twice (Rust `sag2-cli build`, Python
`CorpusIndex`), and compares the semantic rows the plan names:

* every `chunks` row — `id`, `document_id`, `source_id`, `heading`, `content`,
  `spans`, plus the Gate D columns `title`, `full_doc`, `characters` — and the
  row count;
* `documents` (distinct `document_id`) and `freq_keys` counts;
* every key of `index_statistics.data`; `diversity_idf` is compared as raw
  `f64` bits (Gate D's `eq_f64_bits`);
* `metadata.signature`;
* `CorpusIndex.match_query` bytes over a fixed query set (quotes, `NEAR`, `*`,
  CJK, combining marks, mixed case, and the alias/`repair_names` keys the anchor
  titles create).

Whole-file bytes are deliberately out of scope: the two sides link different
SQLite builds.

## Usage

```sh
cargo build -p sag2-cli
python3 tools/differential/run.py                      # seeds 1-5
python3 tools/differential/run.py --seeds 1 --no-minimize
python3 tools/differential/run.py --corpus <corpus.jsonl> --out <dir>
```

`--reference` and `--cli` default to `../SAG-Benchmark/sag2/scripts` and
`target/debug/sag2-cli` relative to this repository.  The output directory
receives `seed-<n>.json`, `summary.json`, `summary.md`, and (when a divergence
is found) `repro/<n>/` with the minimised `corpus.jsonl`, `case.json` and a
`README.md` naming the rerun command.  Build directories live under the output
directory; `--keep` retains them.

Generation and comparison are pure functions of the seed and the reference
source: two runs produce byte-identical `summary.json` and repro corpora.
`PYTHONHASHSEED=0` is set by re-exec so the reference's `set`-derived
`diversity_idf` stream stays stable.

## Reference environment

`pyuca` and `tiktoken` are stubbed in `sys.modules` and
`load_rank_extension` is a no-op: nothing compared here uses them, and the C
ranking extension would otherwise be compiled on first use.  Bytecode is kept
out of the read-only reference checkout.

The interpreter and its Unicode/`regex` versions are recorded per run in
`environment` (see `summary.json`); the plan's pin differs from a plain
`python3` host, so folding or `\w` findings must name the side whose tables
produced them.
