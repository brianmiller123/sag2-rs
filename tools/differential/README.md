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
python3 tools/differential/run.py                      # seeds 1-5, 210 documents each
python3 tools/differential/run.py --seeds 6 --documents 300   # batch-crossing round
python3 tools/differential/run.py --seeds 1 --no-minimize
python3 tools/differential/run.py --corpus <corpus.jsonl> --out <dir>
```

The query-result stage is opt-in:

```sh
cargo build -p sag2-bench
python3 tools/differential/run.py --with-queries --seeds 1,2,3,4,5 --prune-corpus --out <dir>
python3 tools/differential/test_query_comparator.py   # comparator regressions, no build needed
```

`--with-queries` compares the actual retrieval results (`sag2-bench dump`
against an in-process reference run with the real `native/sag_rank.c`
extension, `query_reference.py`) at both ends of the documented limit range
(`--limit 100` and `--limit 1`): hop-0 chunk/document ids and `sag_bm25` scores,
the pruning decision, `frequency(term)`, every `expansion_terms` field (the
reference driver recomputes `idf`, which the reference does not return), the
per-term restricted rankings and the `retrieve_expansion` interleave.  Ids,
order, counts and strings are exact; every float is compared by `f64` bits and
a mismatch reports its ULP distance (`compare_query.py`).  `--prune-corpus`
adds a corpus built so the pruning branch accepts, and asserts that decision.
`--bench` defaults to `target/debug/sag2-bench`.

The comparator's table is 19 independent comparisons plus three length
diagnostics (`query.hop0.count`, `query.expansion.count`,
`query.interleave.count`): each count is the length of a sequence the
comparator already compares element by element, so it narrows a difference to
a size rather than adding an independent check.

The comparison's query-shaped boundaries are deliberate and measured:

* the empty query (`""`) gives both sides the empty expression, which SQLite
  refuses (`fts5: syntax error near ""`); the error identities agree;
* a single-token query;
* a query with more distinct tokens than `match_query`'s 80-term cap (the
  expression carries exactly 80 terms and still ranks/expands);
* `--limit 1` and `--limit 100`, the smallest legal limit and the search
  default (the smallest pruning-enabled limit);
* `excluded` is empty for the hop-0 retrieval only; the expansion hop excludes
  every hop-0 hit, and non-empty `excluded` sets are covered by Gate A
  (`golden/retrieve.jsonl`, limits 1/7/99/100 and set sizes 0–160), not by this
  stage.

The dump's `#` header is authoritative: `compare_parameters` reports a
mismatch between the requested/reference parameters (`limit`, `max_hops`,
`seed_k`, `expansion_term_limit`) and the header as a `query.parameters`
comparison error.  `expanded` terms with no alias name carry an explicit
`name present` flag, so a literal `-` never collides with absence.

Errors are compared by identity, not agreement: a port error is one
`query.error` divergence unless *both* sides failed with the same class and
stable detail.  A reference-side `KeyError` is recorded as
`query.reference_refusal` only when its call path is the documented
`sag2.py:672 retrieve_expansion -> sag2.py:418 repair_names -> sag2.py:411
replace` and the key is a quoted string; any other reference `KeyError` (for
example the int-keyed materialisation one) is `query.reference_error` and fails
the run.  The refusal row names the anchor and the surfaces the reference never
produced, and the expansion list it did produce is still compared.  A probe
injects a port error on that refused query and re-runs the comparator: the
injection must add exactly one `query.error` over that run's own baseline items
and change nothing else, so a run that already diverges elsewhere keeps its
diagnostics instead of aborting.  The premise is checked first: when either
record stops at an earlier stage (`expression_error`, `terms_error`, hop-0
`retrieve_error`, `expansion_terms_error`) or the port already errors at
`expansion_retrieve_error`, the comparator never reads the injected field, so
the probe reports `blocked` with the stage named and does not assert; the delta
assertion covers only an injection the comparator read.  The harness records
the probe result in `summary.json`'s `query_probes` (`ran`, `blocked`, `stage`,
`added`, `items`, the baseline and mutated port-divergence counts).

A reference-side collation difference is recorded as
`query.reference_collation`: the reference's `pyuca` dependency is absent, so
the driver sorts with the code-point stub while the port uses the DUCET 9.0.0
table.  The row is emitted only when the term multiset and every per-term value
agree and the order differs within exact-score ties; it is therefore a recorded
reference-environment substitution, not port-side evidence.  This differential
does **not** evidence collation parity — Gate B's `sortkeys` fixtures
(`sk_cp.bin.gz` for every code point, `sk_pairs.bin.gz`, `sk_vocab.jsonl`, all
from pyuca 1.2 / UCA 9.0.0 per `golden/manifest.json`) do.

A run also fails when a content-bearing item only ever compared two empty
sequences (unless the item is listed in `compare_query.MAY_BE_EMPTY`): a zero
must be a measured comparison, not an empty one.  The per-item coverage counts
are persisted in `summary.json`'s `query_coverage`.

`--reference` and `--cli` default to `../SAG-Benchmark/sag2/scripts` and
`target/debug/sag2-cli` relative to this repository.  The output directory
receives `seed-<n>.json`, `summary.json`, `summary.md`, and (when a divergence
is found) `repro/<n>/` with the minimised `corpus.jsonl`, `case.json` and a
`README.md` naming the rerun command.  `case.json`'s `expected`/`actual` pair
and its `measured_divergences` count are measured on the shipped
`corpus.jsonl`, not copied from the seed corpus that first showed the
divergence, so a repro describes the bytes it ships.  Build directories live
under the output directory; `--keep` retains them.

Exit status: `0` every compared item agrees; `1` at least one divergence or a
comparison error (a build failed on either side); `3` the harness cannot
proceed (missing CLI or reference, or a seed's main corpus failing on either
side).  A gate is therefore just `python3 tools/differential/run.py`.

Generation and comparison are pure functions of the seed and the reference
source: two runs produce byte-identical `summary.json` and repro corpora.
`PYTHONHASHSEED=0` is set by re-exec so the reference's `set`-derived
`diversity_idf` stream stays stable.

## Coverage boundary

The seeds cover the JSONL corpus form: `sag2-cli build --input <corpus.jsonl>`
against `sag2.CorpusIndex(db, rows, fingerprint)`.  Documented gaps:

* **256-document prepare batch.** Both builds prepare documents in batches of
  256 (`build.rs` `PREPARE_BATCH_DOCUMENTS`; `sag2.py`'s `islice(inputs, 256)`).
  The default 210-document seeds stay in one batch, so a batch-boundary
  regression — a `chunk_id`/`document_id` reset, a statistics merge lost at a
  flush — would keep them green.  `--documents 300` is the separately reported
  round that crosses it: the second batch holds 44 documents.
* **`source_dir` (contentless) layout.** `IndexOptions::source_dir` writes
  `chunks.start_char`/`end_char` instead of `content`/`full_doc`, a contentless
  `chunk_fts` and a `source_files` sha256 provenance table; the reference
  reaches the same layout through `CorpusIndex(..., source_dir=...)`.  None of
  it is compared: `sag2-cli build` has no flag for it (only the library and the
  Gate C fixtures build it), `port.dump` reads the materialised columns, and the
  P0 reader refuses the layout on open (`OpenError::SourceDirUnsupported`), so
  there is no port read path to compare against.  Chunk offsets,
  `source_files` digests, non-UTF-8 sources and `source_statistics_complete`
  remain covered by Gate C and the port's own tests, not here.
* **Directory corpus input.** `build --input <dir>` is a separate loader
  (title = file stem, `path` = relative path) that still produces the
  materialised schema; `evaluate` always writes JSONL, so that loader's own
  path and fingerprint handling is not compared, while the chunking it feeds is
  (same row shape).
* **Loader errors and cache reuse.** Malformed JSON, non-string fields, and
  rebuilding/reusing an existing index are outside the comparison; every case
  builds into a fresh directory.
* **Port-only columns** are ignored: `CHUNK_COLUMNS` is the reference's nine
  columns, and DDL/`sqlite_master` differences are out of scope by design.

## Rejection probes

An invalid-corpus probe passes only when both sides take their documented
rejection path: the reference raises `ValueError` (its `Corpus row N needs
non-empty title and text`) with zero chunk rows, and the port exits `3` with
the same `BuildError::EmptyDocument` text, no panic, and no `chunks` table.  A
panic (exit 101), a usage error (exit 2), a build that dies before the output is
opened and any chunk row are all reported as divergences.  Both sides leave a
file behind because both open the output path before validating — the reference
keeps the tables it creates before validating, with zero rows; the port keeps
only the empty `metadata` table — so the probe records each side's tables in
`case.json` and requires that the port wrote no index.

Likewise a query that errors on both sides is only agreement when the port's
exit is `3`; a panicking or usage-erroring port is a divergence even when the
reference raised too.

## Reference environment

For the build stage `pyuca` and `tiktoken` are stubbed in `sys.modules` and
`load_rank_extension` is a no-op: nothing it compares uses them, and the C
ranking extension would otherwise be compiled on first use.  The query stage
(`query_reference.py`) replaces that stub with the real
`sag2_rank.load_rank_extension`, records the extension path, its sha256, the
`native/sag_rank.c` sha256 and the compile command, and — on an interpreter
older than 3.12 — shadows `sag2.sum` with CPython 3.12's compensated float
summation so the pruning bound is the reference implementation's documented
semantics.  Bytecode is kept out of the read-only reference checkout.

The interpreter and its Unicode/`regex` versions are recorded per run in
`environment` (see `summary.json`); the plan's pin differs from a plain
`python3` host, so folding or `\w` findings must name the side whose tables
produced them.
