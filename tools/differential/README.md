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
python3 tools/differential/run.py                      # build-only; exits 3 (see Exit status)
python3 tools/differential/run.py --seeds 6 --documents 300   # batch-crossing round
python3 tools/differential/run.py --seeds 1 --no-minimize
python3 tools/differential/run.py --corpus <corpus.jsonl> --out <dir>
```

A bare `run.py` compares only the build surfaces.  It still exits `3`: with
neither `--with-queries` nor `--with-judge` the query stage never ran, and the
query-stage vacuity guard refuses a run whose content-bearing query items never
compared anything.  That exit pre-dates both opt-in flags; add one of them for
a gated comparison.

The query-result stage is opt-in:

```sh
cargo build -p sag2-bench
python3 tools/differential/run.py --with-queries --seeds 1,2,3,4,5 --prune-corpus --out <dir>
python3 tools/differential/test_query_comparator.py   # comparator regressions, no build needed
```

The judge-loop stage is a separate opt-in:

```sh
python3 tools/differential/run.py --with-judge --seeds 1,2,3,4,5 --max-hops 0,1,2 --out <dir>
python3 tools/differential/test_judge_comparator.py   # comparator mutations, no build needed
```

The multi-turn `context` stage is a third opt-in (`plans/context-parity.md`):

```sh
python3 tools/differential/run.py --with-context --seeds 1 --out <dir>
python3 tools/differential/test_ci_check.py            # golden + context mutations, no build needed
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
proceed (missing CLI or reference, a seed's main corpus failing on either side,
a dump the stage cannot parse, a reference driver bug, or a vacuity guard
refusing a stage that compared nothing).  A build-only invocation — `run.py`
without `--with-queries`/`--with-judge` — is therefore exit `3`, not `0`: the
query stage did not run, so its content-bearing items never compared content
and the guard refuses instead of crediting the build surfaces with a query
verdict.  A gate is `python3 tools/differential/run.py --with-queries` (or
`--with-judge`; either stage makes the guard see its own content).

Generation and comparison are pure functions of the seed and the reference
source: two runs produce byte-identical `summary.json` and repro corpora.
`PYTHONHASHSEED=0` is set by re-exec so the reference's `set`-derived
`diversity_idf` stream stays stable.

## Judge loop

`--with-judge` compares the part Q-1 left out: what the search loop does with the
judge's scores.  Both sides are given the same deterministic judge, so the pool,
the scores and the ordering are directly diffable:

```text
jev_score = (sum of the UTF-8 bytes of title + "\n" + content, modulo 997) / 997.0
jev_model = "parity-stub"
```

The Python half is `judge_reference.ParityJudge` — a duck-typed object with only
`score`, so no `JevClient` is constructed and no network path exists.  The Rust
half is `ParityJudge` in `crates/sag2-bench/src/search_dump.rs`.  The byte sum is
an integer and `s % 997` is exactly representable in `f64`, so IEEE-754 division
makes the two sides bit-identical.  The score is content-addressed, so it cannot
hide an ordering difference.

`sag2-bench search-dump --judge parity` emits, per query:

| item | fields |
|---|---|
| `baseline` | rank, chunk id, document id |
| `candidate` | rank, chunk id, document id, hop, `jev_score`, `fusion_score`, `previous_jev_score` |
| `trace.retrieval` | position in the trace, the `RetrievalTrace` as compact JSON |
| `trace.judge` | position in the trace, the `JudgeTrace` as compact JSON |
| `judge.pool.ids` | hop, the ordered chunk ids the judge was handed |
| `judge.pool.values` | hop, the `jev_score` each pooled id carried (`null` before a round scored it) |
| `judge.evidence.records` | hop, the evidence list as received: `id`, `title`, `jev_score`, `previous_jev_score` |
| `usage` | requests, judgments, input/output tokens, batch count |
| `algorithm` | `"SAG2"` |
| `error` | error class, detail |

The pool and evidence rows are recorded by `ParityJudge` itself, because
`JudgeTrace.scores` is `ranked(retained)`: without them the pool order, the
value a duplicate kept in `merged_pool`, and the hop-2 `previous_jev_score`
attach (which never reaches a final candidate) would be unobservable.  The dump
emits one row set per judge round and refuses a round/trace mismatch.

The matrix is `--max-hops` (default `0,1,2`) × two parameter sets × the seeds.
The first set is the reference's own `candidate_k`/`seed_k`/
`expansion_term_limit` defaults, read from `search_sag2`'s signature; the second
is `candidate_k 7` / `seed_k 3` / `expansion_term_limit 5`, which keeps the final
head below the ten-candidate DPP cap and narrows the frontier and the expansion
list.  The dump's `#` header is authoritative and `compare_judge` reports a
mismatch with the requested parameters as `judge.parameters`.

The corpus premise is checked before the reference runs: the port dump's
`# corpus_fingerprint` is the first field of the index's `metadata.signature`,
and it must equal the sha256 of the corpus both builds used.  A mismatch is a
`judge.corpus_fingerprint` divergence and that configuration's reference run is
skipped, because two different corpora cannot be compared.  The reference
surface carries its own index's fingerprint; it is checked after that run and
before the comparison, so a reference whose index certifies another corpus is
reported instead of compared.  (Only the port premise can skip a run; the
reference dump must happen before its own fingerprint can be read.)

Compared items (`compare_judge.py`): `baseline` ids/documents, the final
`candidates` (order, ids, document ids, hops, and every score by `f64` bits),
the judge's own input (`judge.pool.ids`, `judge.pool.values` and
`judge.evidence.records`, including the hop-2 `previous_jev_score` attach),
every `RetrievalTrace` field, every `JudgeTrace` field, `usage`, `algorithm`, the
parameter header, the corpus fingerprint and the error identity.  Counts are
length diagnostics of sequences the comparator compares element by element.
Numbers are compared by the bits of their value: the reference's trace can carry
a Python `int` where the port has `f64` (its `max(0, 0.0)` returns the int `0`
for a zero `query_context_score`, `sag2.py:641`), and both mean the same number;
a value one ULP away still differs by bits.

A port error is one `judge.error` divergence unless both sides failed with the
same identity; a reference-only failure is `judge.reference_error` and fails the
run.  The reference driver records an exception as that error datum only when
its class, message and traceback are together one of the documented failure
signatures: the hop guard's `ValueError`, raised from its `sag2.py:942` frame
with its exact message; an FTS5
expression-parser message raised by a frame that executes `MATCH`
(`sag2.py:446`/`:478`/`:693`, …); or `repair_names`' quoted-string refusal key,
whose innermost frames must be the documented
`match_query`/`retrieve_expansion` -> `repair_names` -> `replace` path
(`sag2.py:421`/`:672` -> `:418` -> `:411`) — the same anchor the query stage
uses.  Each record carries that `call_path`.  Any other
`ValueError`/`KeyError`/`sqlite3` error is a driver bug — including a `KeyError`
from the driver's own materialisation lookup (`seed["jev_score"]`,
`sag2.py:606`) and a schema error such as `no such column: id`, which shares its
message with the FTS5 column-filter refusal — and it aborts the run as a harness
failure (exit `3`) instead of reading as agreement.  A run where a
content-bearing item only compared empty lists is refused, like the query stage
— including a stage that ran and compared nothing at all (every query failing
identically).  `judge.pool.values` counts as content only when a carried round
(index >= 1) holds a non-null value: round 0 is the pre-judge pool, so neither
`[None] * n` nor a round-0 value is evidence that a carried value was compared,
and a hop-0-only run is refused rather than credited with that item; from round
1 on the carried score is compared and counted.  `judge.candidates.previous_jev_scores`
is compared but not coverage-tracked: every final candidate is a post-judge
object, so the field is `null` on both sides, and the attach is the evidence
item.

The reference's absent `pyuca` makes its driver sort expansion terms with the
code-point stub.  A difference is recorded as reference-side
`judge.reference_collation` (the port's DUCET order is the correct one; Gate B's
`sortkeys` fixtures are the collation evidence), never as a port divergence,
only when the reference's terms inside each tied-score run are the
code-point-sorted prefix of that run's union of both sides' terms.  That is
what the stub must select — including a membership change at the
`expansion_term_limit` cutoff — and it rejects a substitution the stub could not
have made.  A term that sorts after the reference's cutoff is indistinguishable
from a legitimate DUCET pick without `pyuca`; the recorded row discloses that
residual.

## Multi-turn `context`

`--with-context` adds the plan's `plans/context-parity.md` §4 matrix: the
branches `search_sag2` turns on when its `context` argument is not `None`
(`sag2.py:831-846`).  The point of the stage is that **neither side
re-implements the state builder**:

* the reference runs the real `JevClient.score` — `object.__new__` skips
  `__init__` (no session, no tokenizer download), a stub `encoding` replaces
  `tiktoken`, and only `request` is overridden to record each payload and
  answer it;
* the port runs the real `BatchedJudge` — `ParityJudge` delegates to it and
  only implements `Transport`.

Each side answers from the payload's own `candidate_title`/`candidate_passage`
with the shared content-addressed score, so a payload difference cannot hide
behind a score difference.

### The context file

`search-dump --context <file.json>` (`judge_reference.dump(..., context=...)`
on the other side) reads the shape `agentic_sag2.py:73-85` sends:

```json
{
  "original_question": "…",
  "evidence": [ {"id": 6, "document_id": 5, "title": "…", "content": "…", "heading": "…"} ],
  "search_history": [{"call": 1, "query": "…", "top20_ids": [6, 1]}],
  "previous_decisions": [{"action": "search", "query": "…",
                          "confirmed_relations": [{"subject": "…", "relation": "…",
                                                  "object": "…", "evidence_ids": [6]}],
                          "unresolved_relations": ["…"]}]
}
```

The four top-level keys are type-checked strictly: `original_question` is a
string, `evidence` an array of objects (`id` integer, `title`/`content`
strings, `heading` a string when present), `search_history` an array of objects
whose `call` is an integer and whose `top20_ids` is an integer array, and
`previous_decisions` an array.  A violation is a usage error (exit 2) raised
**before the index is opened**.  Extra top-level keys — the real caller also
sends `confirmed_relations`/`unresolved_relations` — are ignored, exactly as
the reference's dict semantics ignore them.  Key order is preserved: a
duplicate key keeps its first position and its last value, like a Python
`dict`, and integers stay integers (no `f64` round trip).

Two input limits are the port's own, both usage errors (exit 2):

* **JSON integers are `i64`.** `Value::Int` is 64-bit, so
  `9223372036854775808` is refused with `integer <value> does not fit in 64
  bits` where CPython's arbitrary-precision `int` would carry it into the
  state.  Chunk ids, `call` counters and `top20_ids` are 64-bit ids, so the
  narrowing is unreachable from `agentic_sag2.py`; it is a documented
  divergence from the reference, not a silent one.
* **Nesting is limited to 128 levels.** The reader is recursive, so deeper
  input (including inside an ignored extra key) is refused as malformed JSON
  instead of overflowing the stack.

`--context` affects the judge only; the plain `dump` stage neither accepts nor
reads it.

### The cell matrix

`contexts.py` is the single definition.  The harness derives a cell's context
from one context-free turn of one query (the first whose base run reaches three
hops and whose retrieval carries both `candidate_heading` cases); the golden
pins `q0` and the same derivation, and every cell's context is committed as
JSON in `reference/context.json`.

| cell | max_hops | context | asserted branch |
|---|---|---|---|
| `none` | 2 | none | baseline; turn 1 of the chain |
| `empty-history` | 0 | `search_history: []`, evidence non-empty | state holds only `original_question` + `previously_retrieved_evidence`; `original_question ≠ query` |
| `empty-history-score` | 2 | same | the hop-2 state's evidence keeps `previous_jev_score`; `evidence_score_note` |
| `merge` | 1 | non-empty history, evidence reversed against the round and retitled | merged positions come from the context, values from the current round; no `previous_jev_score` |
| `merge-heading` | 1 | same, plus one headed and one bare context-only entry | both `heading` cases in the state |
| `history` | 1 | non-empty history | `current_search_query`, `retrieval_history`, `previous_decisions`, `history_note` |
| `hop2-score-note` | 2 | non-empty history | `evidence_score_note`; the hop-2 evidence records carry the transferred `previous_jev_score` |
| `history-empty-evidence` | 1 | non-empty history, `evidence: []` | the history keys come from `search_history` alone; the merged list is exactly the current round's evidence (from hop 1 on) |
| `context-shapes` | 0 | non-empty history; ten evidence entries: a repeated id, a present-but-empty `heading`, a `previous_jev_score`, nine unique ids (> `candidate_k` 7), and `previous_decisions` with `null`/bool/float/astral text/U+0085/U+2028/U+2029 | first position + last value for the repeat; the empty heading is omitted; `previous_jev_score` is dropped by the merge; nothing is truncated to `candidate_k`; `previous_decisions` is carried verbatim |
| `unicode` | 0 | CJK/astral/quote/backslash in the question and evidence | those bytes survive verbatim in the state |
| `chain` | 1 | derived from turn 1 | the real turn-1 → turn-2 link, with turn 1's full candidate objects |

The chain runs turn 1 (`max_hops 2`, no context), takes its returned candidates
as turn 2's `evidence` in rank order, and builds `search_history` from turn 1's
hop-0 retrieval and `previous_decisions` citing a returned id.  `evidence` is
the caller's object, not a reduced one: every `chunks` column the reference's
`SELECT *` returns (`id`, `document_id`, `title`, `heading` — including `""` —
`content`, `full_doc`, `spans`, `characters`, `source_id`) plus the loop's
`hop`/`fusion_score`/`jev_score`.  The BM25 `score` is the one returned field
the differential record does not keep (it is not part of the compared surface).
In the harness the derivation happens in the run; in `ci_check.py` it is
re-derived from the port's own `none` record and compared with the committed
context as the `context.chain` row before it is used, so a port whose turn 1
drifted is named instead of being fed a context it never produced.

`contexts.check_branches` is the non-vacuity guard (exit 3): all eleven cells
must be present, each cell's state must contain/exclude the keys its branch
forces, at least two states must differ, a duplicate id must be merged with the
current round's value, `heading` must be present and absent, and a context
evidence state must carry `previous_jev_score`.  The context-only shapes a
round-reduced matrix would miss are declared by branch flags and proved from
the cell's own context: an empty evidence list under a non-empty history, a
repeated id (first position, last value), a present-but-empty `heading`, a
context entry carrying `previous_jev_score` (the merge must drop it), more
context entries than `candidate_k`, and `previous_decisions` carried verbatim.
A cell that loses the input shape it was written for is therefore refused
instead of credited with agreement.  The measured counts are stored in
`reference/context.json` and re-checked on load.

### Compared rows

The port emits these rows only with `--context` (the context-free judge stage
keeps the Q-2 surface and the golden's byte budget):

| item | fields |
|---|---|
| `judge.payload.state` | hop, the exact `compact_json(state)` string |
| `judge.payload.state_sha256` | hop, the sha256 of that string |
| `judge.payload.questions` | hop, batch index, the batch's ordered `candidate_{id}` questions as compact JSON |
| `judge.payload.heading` | hop, batch index, one flag per question: whether it has `candidate_heading` |
| `judge.payload.batch` | hop, batch index, question count (recorded, never compared) |

`compare_judge.py` compares, per hop: `judge.payload.count` (a length
diagnostic), the state string byte for byte (a difference reports the first
differing **UTF-8 byte offset** with both windows), its sha256, the question set
as one exact compact-JSON string (key order and every question's bytes), and
the `candidate_heading` flags.  Every existing row — pool, evidence, trace,
candidates, usage, algorithm, parameters, fingerprint — is kept.

A dump row is split on `"\n"` only, never `str.splitlines()`: the state carries
caller text verbatim, `compact_json` leaves U+0085, U+2028 and U+2029 literal,
and Python's `splitlines()` breaks on those three code points (the dump's own
escape only encodes `\\`, `\t`, `\n` and `\r`).  The golden's `context-shapes`
cell carries all three, so every `ci_check` run exercises the reader on them.

### Not compared

1. **Token counting.** The reference's `encoding` is a stub, so
   `state_tokens`/`estimated_input_tokens` are constant there while the port
   counts real o200k tokens.  Both sides report the Q-2 accounting
   (`requests` = judge rounds, zero input/output tokens, `batches` = `[]`), and
   `JudgeTrace.batches` is normalised the same way.
2. **Batch boundaries.** The stub encoding always fits in one reference batch;
   the port's real counts could split.  The question lists are compared as one
   ordered union, and the recorded `batches` sizes are not compared.
3. **The 32000/64000-token budget errors.** They depend on real token counts
   and cannot trigger here.  Gate C-2 compares no split; the boundaries are
   pinned by `crates/sag2/tests/judge_budget.rs` (32000/32001, 64000/64001,
   a multi-request round).
4. **Nothing else in the state.** `state` itself, every question (including
   whether it carries `candidate_heading`), every score, the trace and the
   final ranking are compared byte for byte.

### Mutation battery

`test_ci_check.py` injects the plan §7 regressions into the port's observed
payload (the committed golden stays untouched, so the load guards pass):

| probe | named row |
|---|---|
| `history_note` text change | `judge.payload.state` |
| merge order reversed (current round first) | `judge.payload.state` |
| merge value taken from the context | `judge.payload.state` |
| empty-history state loses `previous_jev_score` | `judge.payload.state` |
| `original_question` falls back to `query` | `judge.payload.state` |
| `candidate_heading` forced present | `judge.payload.heading` |
| `candidate_heading` forced absent | `judge.payload.heading` |
| `previous_decisions` keys sorted | `judge.payload.state` |
| one trailing state character | `judge.payload.state` + `judge.payload.state_sha256` |

Each is exit 1.  Editing the committed golden itself is the other direction:
the load-time guards refuse it with exit 3 (a dropped cell, a stale
`state_sha256`, an altered `max_hops`, a lost `previous_jev_score`, or a changed
`context` selector), which is why the probes target the port's payload.

## Coverage boundary

The seeds cover the JSONL corpus form: `sag2-cli build --input <corpus.jsonl>`
against `sag2.CorpusIndex(db, rows, fingerprint)`.  Documented gaps:

* **256-document prepare batch.** Both builds prepare documents in batches of
  256 (`build.rs` `PREPARE_BATCH_DOCUMENTS`; `sag2.py`'s `islice(inputs, 256)`).
  The default 210-document seeds stay in one batch, so a batch-boundary
  regression — a `chunk_id`/`document_id` reset, a statistics merge lost at a
  flush — would keep them green.  `--documents 300` is the separately reported
  round that crosses it: the second batch holds 44 documents.
* **`source_dir` (contentless) layout.** This is now a compared read path —
  see the next section.  The build differential (`run.py`) still does not
  compare it: a contentless index's `metadata.signature` carries the absolute
  source path, so two builds in different directories cannot be byte-identical,
  and `port.dump` reads the materialised columns.  The dedicated differential
  below covers chunk offsets, `source_files` digests, the read rows and the
  error semantics, and Gate D's `C6-source` fixture covers the built file.
* **Directory corpus input.** `build --input <dir>` is a separate loader
  (title = file stem, `path` = relative path) that still produces the
  materialised schema.  Its walk is compared with the reference's only tree
  walk, `build_enterprise_index.py` (`:34-42`: `sorted(source.rglob("*.txt"))`,
  each file's bytes and relative path recorded), by
  `python3 tools/differential/directory_corpus.py` (`--reference`,
  `--sag2-cli`, `--sag2-bench`, `--out`; exit `0` agreement, `1` a named
  divergence, `3` the harness cannot proceed).  The fixture carries nested
  directories, a name with a space, a file symlink, a non-ASCII directory and
  the `Guide` / `Guide-mirror` pair.  The order is the reference's rule:
  `pathlib` compares path components in code-point order
  (`PurePath.__lt__`) — which for UTF-8 names, on Linux, is also how
  `PathBuf` orders them — so
  every `Guide/…` row precedes `Guide-mirror/…` and a whole-string sort would
  reverse that pair.  Two port builds are compared because the two binaries
  prove different things.  `sag2-cli build --input <dir>` writes a
  materialised index, which carries no `source_files` row, so what it proves
  is the ordered `relpath` + digest list: the corpus fingerprint in its
  `metadata.signature` must equal the documented formula (`sha256` over
  `relpath\0sha256(bytes)\n`) computed over the reference's `documents.jsonl`
  rows.  `sag2-bench build --input <dir> --source-dir <dir>` writes the
  contentless layout, and its `source_files` triples
  `(document_id, path, sha256)` are compared with the reference's element by
  element.  Limits: the reference has no general directory loader, so the
  comparison is against that one tree walk (`.txt` files,
  `<source_id>__<slug>` names); title derivation is a dataset convention and
  is not compared (the reference's `<slug>` with hyphens as spaces, the
  port's file stem); the two fingerprints differ by definition (a content
  digest versus a size-and-mtime inventory); directory symlinks are not
  compared — with `documents/shortcut -> Guide/nested` added, the reference's
  walk (`pathlib` on 3.10) does not descend and lists the same seven files,
  `sag2-cli` follows the link and loads eight rows
  (`shortcut/a04__detail.txt`, the one file under the link's target), and
  `sag2-bench` does not descend but takes the link for a file and stops with
  "Is a directory" (exit 3); the probe asserts the reference's and `sag2-cli`'s
  walks against the documented one, and `sag2-bench`'s exit status only.  The
  reference ran in the harness's environment ("Reference environment" below).
  The same tree and order are pinned in-process by one unit test per loader
  (`corpus::tests` in both `corpus.rs`), and so is the directory symlink
  (`shortcut -> Guide/nested`: followed by `sag2-cli`, "Is a directory" for
  `sag2-bench`); the chunking the loader feeds is compared by the seeds (same
  row shape).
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

## CI golden (`ci_check.py`)

The seeded harness above is a developer tool: it needs the Python reference,
`jieba`, `regex` and the compiled `sag_rank` extension.  CI has none of those,
so the shapes that found real bugs are frozen in `golden/` and re-checked by a
compare-only checker:

```sh
python3 tools/differential/ci_check.py --golden tools/differential/golden
python3 tools/differential/ci_check.py --golden tools/differential/golden \
    --work /tmp/golden-run      # keep the index, the port dumps and report.txt
```

`golden/` holds a 71-row `corpus.jsonl` (pure CJK, CJK+Latin, astral, combining
marks, duplicate documents, empty/**null**/absent `path`, `null`/empty `idx`,
trailing-slash `path`, `.md`/`.markdown`/`.MD`, an over-long line, CRLF, alias
anchors, and two class selectors below), a 13-row `queries.tsv` (quote, `NEAR`,
`*`, CJK, combining, mixed case, the 80-term cap, the empty expression and the
wide `anchor` query), and the reference's three stages —
`reference/build.json`, `reference/query.json`, `reference/judge.json` and
`reference/context.json` (the multi-turn matrix documented below).
`manifest.json` records every file's sha256 and byte count, the corpus
fingerprint, the corpus row/byte counts, the run `selectors` block and its
`selectors_sha256`, the reference environment (CPython, Unicode, `regex`,
`jieba`, SQLite, the `sag_rank` extension's sha256 and the reference sources)
and a `classes` block naming which interpreter decides the Unicode classes the
corpus pins.  JSON is canonical compact (sorted keys); `jq -S .` renders it for
review.

Two class selectors in the corpus exist only to keep the build surfaces honest:
U+A7DC and U+105C0 (assigned after Unicode 13) are letters for the `regex`
module's `\p{L}` but not for CPython 3.10's `str.isalnum()`, which is what
`diversity_tokens` follows (`[^\W_]`).  They must therefore never become terms,
so a regression to the regex class adds keys to `diversity_idf` (the FTS5 `body`
vocabulary in `statistics.frequencies` is unaffected — it does not see query-side
diversity tokens).  A row with a present `"path": null` pins the Markdown branch
that null shares with `""`/absent.  `ci_check.py` scans the corpus for both and
refuses a golden that lost them.

The judge stage carries two records.  `pinned` uses
`candidate_k 7`/`seed_k 3`/`expansion_term_limit 5` (explicit flags) on the
seven query-stage qids, keeping the artifact small.  `defaults` runs `q0` and
the wide `q12` **without** the three flags, so the port's own default constants
(`100`/`10`/`20`) are what the dump header has to report; the corpus is built so
`q12`'s hop-0 retrieval returns 12 hits and its hop 2 sees 21 incoming
candidates, which makes `protected` (hop 0's first five), `rank_dpp(final[:10])`
and the hop-2 `take(20)` actually bind.  `ci_check.py` re-measures those counts
from the committed record and refuses a golden where they stopped binding.

The result stages replay the `result_qids` subset of `queries.tsv`, not all 13
queries: the quote/`NEAR`/`*` expressions are build-stage checks because the
reference's `retrieve_expansion` raises on them, and the combining/alias
queries stay build-stage-only because they tie on expansion score where the
reference's absent `pyuca` orders by code point.  The judge stage does **not**
encode that tie on this golden (the baseline records no reference-side item);
those five shapes are expression coverage by design.  Every shape remains in
`queries.tsv` and the build-stage `match_query` comparison.

`ci_check.py` pins the run set in code: the manifest's `selectors` block must
equal it in both directions (a dropped *or* extra limit, hop, configuration,
result qid, rejection probe or coverage selector is exit 3), the recorded
`selectors_sha256` must match the block, and the recorded stages must cover
exactly the selectors (limits, hops, per-configuration qids, `max_hops` and the
judge parameters inside each recorded environment).  It then validates every
sha256 and the directory's file set (a file the manifest does not list is exit
3), recomputes `corpus_documents`/`corpus_bytes` from `corpus.jsonl`, checks the
provenance keys (`python`, `unicode`, `regex`, `sqlite`, `jieba`, the extension
sha256s and the reference sources), builds the corpus with
`sag2-cli build --index-workers 4`, runs `sag2-bench dump` and `search-dump`
plus the eleven `--context` cells, and replays the comparators' comparison
functions (`compare.compare`, `compare_query.compare`,
`compare_judge.compare`) plus the documented rejection
of empty/whitespace title/text (exactly exit 3, the documented message, no
`chunks` table and no `metadata` row; that shape cannot live in a corpus that
must build).  Malformed JSON or a wrong shape anywhere in the golden is exit 3
with the file and reason, never an uncaught traceback.  It refuses a vacuous
comparison using the comparators' coverage tables and imports neither `jieba`,
`regex`, the `sag_rank` extension nor the reference itself.  Any port-side
divergence prints its named item once and exits 1.

### Refresh protocol

The golden is regenerated only by a developer, against the reference checkout:

```sh
python3 tools/differential/export_golden.py            # writes tools/differential/golden/
python3 tools/differential/export_golden.py --reference ../SAG-Benchmark/sag2/scripts
```

Required environment for the export: the reference's own interpreter —
**CPython 3.10.18 with Unicode 13.0.0** on this host (the `str.isalnum()` tables
`diversity_tokens` follows), plus `regex` 2026.9.3, `jieba` 0.42.1, SQLite
3.50.2 and the `sag_rank` extension compiled from `native/sag_rank.c`.  The
manifest records all of them; `ci_check.py` pins `python` and `unicode` exactly,
so an export under another interpreter is a deliberate, reviewed constant
update, not a silent refresh.  `export_golden.py` pins `PYTHONHASHSEED=0`,
writes canonical bytes, refuses a wide record that stopped binding the caps and
prunes files the manifest does not list.

Procedure:

1. Run the export twice into two scratch targets (the default `--golden` writes
   the committed tree, so never rely on it for this check); `diff -r` the two
   scratch copies and the committed `golden/` — all three must be
   byte-identical:
   ```sh
   python3 tools/differential/export_golden.py --golden /tmp/golden-a
   python3 tools/differential/export_golden.py --golden /tmp/golden-b
   diff -r /tmp/golden-a /tmp/golden-b
   diff -r /tmp/golden-a tools/differential/golden
   ```
2. Review the diff.  The dumps are one line each, so compare them through
   `jq -S .` (or `python3 -m json.tool`):
   ```sh
   git show HEAD:tools/differential/golden/reference/judge.json | jq -S . > /tmp/judge.before.json
   jq -S . tools/differential/golden/reference/judge.json > /tmp/judge.after.json
   diff -u /tmp/judge.before.json /tmp/judge.after.json
   ```
3. Run the checker and its suite against the regenerated golden; both must
   pass, and `ci_check.py` errors on any file in `golden/` the manifest does not
   list (a stale leftover reference file is a failure, not ignored).  Run the
   suite of `tools/ci/compare_bench.py` alongside them: the `differential-golden`
   job runs it as its own step (`bench comparator tests`), and it needs no
   binary.
4. Commit the golden and the manifest together.  Never edit a reference dump by
   hand, and never relax a selector to make a run green: a dropped stage is
   exit 3.

```sh
python3 tools/differential/export_golden.py
python3 tools/differential/test_ci_check.py
# the suite of tools/ci/compare_bench.py, the bench-determinism gate's comparator
python3 tools/ci/test_compare_bench.py
python3 tools/differential/ci_check.py --golden tools/differential/golden
```

`test_ci_check.py` is the checker's own regression suite: per-stage mutations,
every selector dropped/altered/extended, the digest, the corpus counts, the
provenance, malformed manifests and payloads, the extra-file rule, the
rejection exits and messages, the coverage guards, the vacuity guard and the
binding guard.  It needs no binary and no reference.

The `differential-golden` CI job builds both release binaries on
`ubuntu-latest`, runs `test_ci_check.py`, the suites of the comparators the
checker replays (`test_query_comparator.py`, `test_judge_comparator.py`) and of
the `bench-determinism` gate's comparator — `tools/ci/test_compare_bench.py`,
the suite of `tools/ci/compare_bench.py` (`crates/sag2-bench/README.md`, "CI
determinism gate") — and the PUD recall harness's self-test,
`python3 tools/recall/test_pud.py`, then the checker command above with
`--work "$RUNNER_TEMP/differential-golden"`, then the same checker once more
on the contentless golden — `python3 tools/differential/ci_check.py
--source-golden --bench target/release/sag2-bench`, with `--work
"$RUNNER_TEMP/differential-source-golden"` — and uploads both directories
(index, port dumps, `report.txt`) with `if: always()` so a red run is
diagnosable.  It asserts no timing value.  Total golden size and the
checker's runtime are bounded by the plan (500 KB / 5 minutes).

## Contentless (`source_dir`) read path

`CorpusIndex` can be built with `IndexOptions::source_dir`
(`sag2-bench build --source-dir`, and the Gate C/D fixtures): `chunks` stores
`start_char`/`end_char` instead of `content`/`full_doc`, `chunk_fts` is
contentless (`content=''`) and `source_files(document_id, path, sha256)` records
the source the build read.  The reference reads that layout by rebuilding each
chunk from the file (`sag2.py:533-558`), and the port now does the same:

* `QueryOptions::source_dir` (CLI: `--source-dir` on `sag2-cli search`,
  `sag2-bench dump` and `sag2-bench search-dump`) names the tree.  A contentless
  index opened without it is `OpenError::SourceDirRequired`; a **materialised**
  index ignores the value at open, so a wrong directory cannot change a result.
* The body is rebuilt with `sag2_core::source_content_from(spans)` over the
  document's code points — the same slicer the build used, never a second one —
  and `full_doc` is `None`.  `Materializer::materialize` groups the ranked rows
  by `document_id` and fills every hit of one document before reading the next,
  releasing its code points: a query holds **one** document's text, never every
  document it hit, and a chunk's body costs its spans rather than the whole
  document.  (24 documents × 2,000,000 characters, one chunk each: peak RSS
  248 MB with the per-document `Vec<char>` cache — 118 MB with the earlier
  `String` cache — became 64 MB, wall 0.32 s → 0.23 s, dumps byte-identical;
  100 hits in one 4.76 M-character document stay at 0.03 s.)
* Each document is read and digest-checked **once per query** (`Session`): the
  ranked rows are grouped by `document_id` and every document is read exactly
  once, like the reference's per-`retrieve` pass.  Nothing is kept across
  queries: a file changed between two queries is re-read and refused by the
  second (`a_source_changed_between_two_queries_is_refused_by_the_second` in
  `crates/sag2-index/tests/source_dir.rs`).
* The tree is resolved once at open (`signature::resolve`, like
  `sag2.py:203`), so a relative or symlinked `--source-dir` reads — and names in
  its errors — the same absolute tree the reference uses, independent of a later
  working-directory change.
* `source_files.path` is confined to the source tree — a deliberate divergence
  from the reference (audit finding 014).  The reference joins the value with
  Python `Path.__truediv__` semantics (`sag2.py:541`): an absolute path
  replaces the source directory and `..` walks out of it, so an index can name
  any readable file, a special file included.  The port refuses such a value
  with `QueryError::SourcePath` (`source_path`) before any filesystem access,
  and refuses a value that names anything but a regular file the same way: an
  index from someone else must not make `search` read arbitrary files.  A
  symlinked file stays readable, exactly as the builder reads it at build time:
  the check is on the stored value's components, and a symlink is followed
  exactly as at build time, so a link can lead out of the tree only when the
  tree already contains such a link.
* Failure semantics match the reference and never degrade silently (the
  reference raises where noted):

| condition | port | reference |
|---|---|---|
| `source_files` row missing | `QueryError::SourceMissing` (`source_missing`) | `TypeError` on `None["path"]` |
| file deleted/unreadable | `QueryError::SourceIo` (`source_io`) | `FileNotFoundError` |
| `source_files.path` absolute or with `..` | `QueryError::SourcePath` (`source_path`) | **no error**: reads the file the value names |
| `source_files.path` empty or naming a directory | `QueryError::SourcePath` (`source_path`) | `IsADirectoryError` |
| `source_files.path` naming a FIFO or device | `QueryError::SourcePath` (`source_path`) | **no error**: reads it with no length bound |
| sha256 mismatch | `QueryError::SourceChanged` (`source_changed`), message `Source changed since indexing; rebuild the index: <path>` | same `ValueError` |
| not valid UTF-8 | `QueryError::SourceNotUtf8` (`source_not_utf8`) | `UnicodeDecodeError` |
| `spans` outside the source | `QueryError::SourceSpans` (`source_spans`) | **no error**: `source[start:end]` clamps and returns a truncated body (`reference_lossy`) |
| `spans` with `start > end` | `QueryError::SourceSpans` (`source_spans`) | **no error**: `source[start:end]` is `""`, a body the row did not select (`reference_lossy`) |
| negative `spans` | `MalformedRow { column: "spans" }` (`malformed_row`) | **no error**: Python indexes from the end and invents a body (`reference_lossy`) |
| `spans` not a list of pairs (floats, strings) | `MalformedRow { column: "spans" }` (`malformed_row`) | `TypeError`/`ValueError` |

### `source_dir.py` (differential) and `golden-source/` (CI)

`python3 tools/differential/source_dir.py` is the cross-implementation run:

1. the reference builds the contentless index from a 10-row corpus (Latin, CJK,
   astral, a nested path, a duplicate row, two chunks on one document, a
   combining mark, CRLF newlines and a three-span chunk) and queries it;
2. the port `sag2-bench dump --source-dir` reads the **same database** and its
   hop-0 rows and full chunk DOM are compared field by field (ids, order, score
   bits, `spans`, `characters`, `source_id`, and the sha256 of the body the
   reader materialised);
3. the port builds the same corpus and its `chunks`, `source_files`, counts,
   statistics and normalised signature are compared with the reference's, and
   the reference reader then reads the port's database;
4. an absolute-path row (differential only) is a **pinned divergence**: the
   reference serves the file it names (`Path.__truediv__`), the port refuses
   it with `source_path` because `source_files.path` is confined to the source
   root (audit finding 014); the run asserts both;
5. nine mutation probes run on copies of the index and source tree: byte change,
   deletion, truncation, non-UTF-8 (with a matching digest), out-of-range spans,
   `start > end` spans, negative spans, a tampered digest and a missing
   `source_files` row.  Each must be caught on both sides; the malformed-span
   probes are the documented exceptions above — the port refuses, the
   reference's silently invented body must differ from the row's own content
   (`reference_lossy`);

The cross-query freshness probe — one `dump` process, two queries, the source
rewritten between them through a FIFO — was removed with the confinement
change (audit finding 014): a source that is not a regular file is
`QueryError::SourcePath` by design, so the reader refuses the FIFO and the
probe can no longer hand it a second body.  The property it pinned — the
document cache lives for one public query, not for the handle — is held by
`a_source_changed_between_two_queries_is_refused_by_the_second`
(`crates/sag2-index/tests/source_dir.rs`), in-process and without a FIFO.

Exit `0` = every row agrees and every probe was caught; `1` = a named
divergence; `3` = the harness cannot proceed.  `--export-golden <dir>` writes
the reference rows, the corpus, the source tree and the manifest; it refuses to
write unless the port already reproduces every row.

This run is **local-only**: it imports the Python reference
(`../SAG-Benchmark/sag2/scripts`, with `jieba`/`regex`/the compiled
`sag_rank` extension), which no CI job has.

`golden-source/` is the frozen result (its own manifest, selector pins,
`SOURCE_SIZE_LIMIT` and `format`, independent of `golden/`, which stays at its
own budget).  `python3 tools/differential/ci_check.py --source-golden` replays
it without a reference: it rebuilds with `--source-dir`, compares the build and
read rows through the same comparators, re-runs all nine probes against the
port build, and refuses a golden that a contiguous
`start_char..end_char` slicer would pass — `multispan.md`'s chunk has three
spans whose last gap is `"\n\n# Multi span\n\n"`, not `"\n\n"`, so its
committed body is the span join only (`ci_check.join_discriminating_rows`).
`test_ci_check.py` mutates the committed tree (dropped/altered selector, stale
digest, altered/missing/unlisted file, reordered queries, changed probe list,
changed interpreter pin, corpus/source digest mismatch) and each mutation must
exit `3`; faked port surfaces must produce exit `1` naming the item.

`dump`'s per-term re-reads are reference-parity, not a defect: with
`--max-hops 1` the diagnostic block materialises each expansion term's ranking
separately (`sag2.py:699-710` also calls `retrieve` per term, each with its own
document cache).  The public `retrieve_expansion` path reads each document once
per query; only that per-query probe is a contract.

## Reference environment

The harness runs the reference under **CPython 3.10.18**, the certification
host's interpreter, although the reference declares `requires-python = ">=3.11"`
(`../SAG-Benchmark/sag2/pyproject.toml`): a documented deviation of the
certification instrument.  `jieba` and `regex` are installed (the versions
every run's `environment` records) and `pyuca` and `tiktoken` are stubbed, as
the next paragraph says.  `hashlib.file_digest` (3.11+), which `sag2.py:1048`
calls, is therefore backported: `reference.py` carries CPython's function
verbatim in algorithm (3.12.3), and an interpreter that has its own keeps it.
The first import prints what it made — `reference environment: python 3.10.18;
hashlib.file_digest backported by the harness; tiktoken and pyuca stubbed by
the harness` — so a run is never mistaken for a native 3.11 one.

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
