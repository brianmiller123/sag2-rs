# sag2-bench

An offline benchmark harness for the SAG2 build and query paths. It answers one
question — *did this change make the machine do less work?* — with numbers that
come from two committed revisions measured on one machine, and it deliberately
refuses to answer any other.

```text
sag2-bench build  (--input <jsonl|dir> | --synthetic docs=N,words=M[,seed=S]) --output <dir> [options]
sag2-bench query  --index <path> --queries <tsv> [options]
sag2-bench recall --index <path> --qrels <tsv> [options]
```

`--help` on any subcommand prints the authoritative option list. The harness has
**no external dependencies** — only `sag2` by path — and every run works offline
(`cargo build --offline`).

## What each subcommand measures

### `build`

Builds a corpus into a fresh index `--repeat` times (the first pass is warmup and
is discarded) and reports, per repeat:

| metric | meaning |
|---|---|
| `wall_ms` | wall clock for the build of one index |
| `documents`, `chunks`, `freq_keys` | deterministic counts from the public corpus API |
| `index_bytes` | bytes the index occupies on disk |
| `rss_peak_kib` | absolute peak RSS (`VmHWM`), so it never decreases |
| `rss_hwm_growth_kib` | how much the peak grew during that repeat (legitimately `0` once nothing new peaks) |

The deterministic counts are compared against the warmup. A difference prints
`DETERMINISM: MISMATCH` and exits `3`: a rebuild that produces a different index
is a correctness regression, not a measurement. `--repeat 1` has nothing to
compare and says so.

`--keep` keeps the last index at `<output>/index/` so `query` and `recall` can
use it. The index **file** is `<output>/index/index.sqlite`; `--index` wants the
file, not the directory.

### `query`

Runs a query set against an existing index. One warmup pass over the whole set is
discarded, then `--repeat` measured passes are timed. Per query it reports
nearest-rank `p50_ms`/`p95_ms`, `hops` (distinct hop labels in the trace), the
mean `retrieval_count`, the `expansion_queries` total, `judge_candidates`, and
the mean `elapsed_ms` the library itself reported. The `# qps` metadata line is
total measured query executions over summed measured wall time.

Counts are deterministic and are checked for drift across passes; a drift exits
`3` rather than reporting the first pass.

### `recall`

Scores a qrels file against the ranked lists the search loop produces: `R@k`
for every requested cutoff and `MRR@k` at the largest cutoff, per language, once
for the fused list and once for the hop-0 baseline. At the default `--max-hops 0`
the fused list **is** the baseline list, so the two columns coincide by
construction — they only diverge once expansion runs. Each query is scored once;
consecutive repeats of the same document are collapsed first.

**Relevance is keyed by `document_id`** — the corpus build-order position, not a
path — because `Hit` exposes no path and `source_files.path` has no public
reader. Reordering the corpus invalidates a qrels file. `--match title` compares
exact `Hit.title` values instead.

## What it deliberately does not do

- **No cold cache.** Every number is warm-page-cache, warm-process. Dropping the
  page cache needs root and a controlled machine; a `build` that reads the same
  files twice is not comparable to one that reads them once. Compare revisions,
  never machines.
- **No page-cache control, no CPU pinning, no isolation.** These are the
  caller's job (`taskset`, a quiet machine). The harness reports what it saw.
- **No latency assertions and no timing thresholds.** Wall clock on a shared
  machine moves by tens of percent between runs; a threshold would encode the
  machine, not the code. Only the deterministic quantities (counts, bytes,
  metric maths) are assertable — in tests, and in the CI gate below that
  compares them against a checked-in golden.
- **No single published number.** A lone timing is not a result. Protocol:
  discard one warmup pass, collect the `--repeat` measured samples — `--repeat`
  counts the warmup, so the default `--repeat 3` yields **two** — and report
  min/median/max. Anything below the observed spread is noise.
- **No relevance claim.** `query` and `recall` drive the real search loop with
  `RankJudge`, a deterministic stub that scores candidate *i* of *n* as
  `1.0 - i/n` and makes no model call. `R@k` under it measures the search loop's
  ordering, not retrieval quality. `judge_candidates` (how many candidates were
  scored) is the honest judge-path counter; token and batch totals are not.

## CI determinism gate

The `bench-determinism` job in `.github/workflows/ci.yml` runs this on every
push to `main` and every pull request:

```bash
cargo build --release --locked -p sag2-bench
target/release/sag2-bench build \
  --synthetic docs=2000,words=400,seed=7 \
  --output "$RUNNER_TEMP/bench-determinism/out" --repeat 3 --format tsv \
  > "$RUNNER_TEMP/bench-determinism/build.tsv" \
  2> "$RUNNER_TEMP/bench-determinism/build.err"
```

The job runs the built binary directly rather than `cargo run`, so cargo's
`Finished`/`Running` chatter cannot land in the captured TSV: stdout is the
table, stderr is the harness's own `index:`/`DETERMINISM:` lines, and both
files are uploaded. `tools/ci/compare_bench.py` compares the TSV against
`golden/synthetic-2000.tsv`: the header lines the golden lists, and its
deterministic metric rows. Its suite is `python3 tools/ci/test_compare_bench.py`
(no build needed); CI runs it in the `differential-golden` job. The
`bench-determinism` job passes only when the run prints `DETERMINISM: OK` (the
harness already exits `3` when a rebuild disagrees with its own warmup) **and**
every gated row matches the golden:

| metric | repeat | golden |
|---|---|---|
| `documents` | warmup, r1, r2 | `2000` |
| `chunks` | warmup, r1, r2 | `2000` |
| `freq_keys` | warmup, r1, r2 | `2011` |
| `index_bytes` | warmup, r1, r2 | `20938752` |
| `wall_ms` | `summary_n` | `2` (`--repeat 3` is one warmup + two measured samples) |

Every gated row is machine-independent: counts, a byte size the code fixes,
and a repeat count. `wall_ms`, `rss_peak_kib` and
`rss_hwm_growth_kib` are printed and kept in the job's
`bench-determinism-tsv` artifact, never compared — they describe the runner,
not the index. `# index_workers` is printed by the run but absent from the
golden for the same reason: it follows the runner's core count.

**A deliberate index-format change updates the golden in the same commit.**
Anything that changes the bytes the build writes — the index writer, the
chunking default, the profile table — changes `index_bytes`, and usually the
counts with it. `golden/synthetic-2000.tsv` *is* the record of the current
format, so the commit that changes the format is the commit that moves the
golden. To refresh it, follow the section below; a golden left behind turns
every later pull request red for a change that was already accepted, and a
golden edited to match an *accidental* drift deletes the regression test — if
the drift was not intended, fix the code, not the golden.

### Refreshing the golden

The golden is generated from a run, never hand-written. From the repository
root, on the same commit that changes the format, run exactly:

```bash
cargo build --release --locked -p sag2-bench
rm -rf target/bench-golden target/bench-golden.tsv target/bench-golden.err
target/release/sag2-bench build \
  --synthetic docs=2000,words=400,seed=7 \
  --output target/bench-golden --repeat 3 --format tsv \
  > target/bench-golden.tsv 2> target/bench-golden.err
```

Copy **from `target/bench-golden.tsv`**, verbatim and in this order, only:

- the six `#` header lines the golden holds — `# sag2-bench build`,
  `# corpus: synthetic docs=2000 words=400 seed=7`, `# fingerprint: …`,
  `# profile: sag2-zh-v1`, `# chunk_chars: …`, `# repeat: 3`;
- the column header `metric<TAB>repeat<TAB>value`;
- `documents`, `chunks`, `freq_keys` and `index_bytes` for `warmup`, `r1`
  and `r2`;
- `wall_ms<TAB>summary_n<TAB><n>`.

**Never copy `# index_workers`.** It is the worker count the run resolved — a
throughput input, not a measured fact — so it follows the machine's core count.
The refresh happens on the machine you are sitting at (say 8 workers); the
runner may resolve 4. A golden that carries the line passes here and fails on
every runner with a different core count, which is exactly the machine
dependence this gate exists to exclude. For the same reason never copy the
`wall_ms` samples (`warmup`/`r1`/`r2`), `wall_ms summary_{min,median,max,mean}`,
`rss_peak_kib` or `rss_hwm_growth_kib`.

The corpus parameters are part of the contract: `golden/synthetic-2000.tsv`
records `--synthetic docs=2000,words=400,seed=7` with `--repeat 3`. A refresh
from different `docs`/`words`/`seed`/`--repeat` measures a different corpus; it
belongs in a different golden file (the `# corpus` and `# repeat` header checks
reject it here), and the workflow comparison must move with it. After copying,
update the table above to the new numbers.

**The comparison is strict about the container, not just the values.** A metric
key that appears twice, a second table (the `metric<TAB>repeat<TAB>value`
header or a `#` banner appearing twice), a non-empty row that is neither a `#`
header nor `metric<TAB>repeat<TAB>value`, and a metric name the emitter does not
document (`wall_ms`, `documents`, `chunks`, `freq_keys`, `index_bytes`,
`rss_peak_kib`, `rss_hwm_growth_kib`) each fail the job and print the offending
line. The golden is therefore a subset of the tool's own TSV with exactly one
table: a hand-written comment inside it is reported as a missing header line,
and a stale table concatenated after a fresh one fails instead of winning
last-write. A new metric in the emitter therefore needs the comparator's
`KNOWN_METRICS` (`tools/ci/compare_bench.py`) updated in the same commit; until
then the job reports the row as unexpected rather than quietly widening what
the artifact may contain.

**Ubuntu-only, deliberately.** The job runs on `ubuntu-latest` alone: the
artifact's `index_bytes` has only been measured on Linux, macOS and Windows
artifact bytes are unverified, and gating on them would assert a platform
nobody measured. The job is a format/intent gate for the platform the golden
was taken on, not a cross-platform guarantee — the workspace tests still cover
the other two operating systems.

**The first run on `ubuntu-latest` is the calibration, not a verdict.** The
checked-in `index_bytes` was captured on the author's Linux machine. The first
`bench-determinism` run on the runner is what establishes that value for
`ubuntu-latest`; if it disagrees, the red run is a platform page-allocation
difference, not evidence that the code drifted. Record the run's value, name
the platform here, and refresh the golden in that same commit. After that
calibration a red `index_bytes` means the format moved. Never weaken the gate
to "print only" to turn a red run green: the value is assertable because each
repeat builds a fresh directory and the bundled SQLite is version-pinned.

## Why zero dependencies, and why no library counters

`criterion` is not vendored and the point of the harness is to run on an *old*
revision: `ab.sh` copies this crate into a worktree at a base revision that does
not ship it, where only the API subset both revisions share exists. A crate with
`sag2` as its only dependency resolves offline anywhere the library itself
builds. The TSV outputs are machine-readable already; `awk` is enough for the
comparison table.

There is no instrumentation inside the library (plan decision DB-4). The most
valuable counter — rows materialised per hop (audit finding Q-1) — stopped being
observable once the fix landed: the waste *was* building ~2000 rows and keeping
~100, so after the fix the number is 100 by construction and a trace counter
cannot attribute time. Instrumenting the hot path would also touch the bytes the
gates pin. What remains measurable from public API only is:

- latency (`SearchResult.elapsed_ms`, outer wall clock, p50/p95, QPS),
- peak RSS and index bytes,
- `RetrievalTrace.count`, `expansion_queries.len()`, the distinct hops,
- `JudgeTrace.count` (candidates scored).

That is the trade: counts and latency, no per-instruction attribution. If
latency noise ever swallows the signal, a feature-gated counter is the escape
hatch, and it is a new decision, not a silent one.

## Profiles

`--profile` accepts the identifiers `Profile::from_str` accepts:

- `sag2-zh-v1` — the certified reference pipeline (NFKC + lower + jieba with the
  post-rules and stopword filter). This is the default and the stream the
  goldens pin.
- `multilingual-v1-<language>` — the word-level pipeline for that language:
  `ja`, `ko`, `th`, `ar`, `ru`, `el`, `vi`, `de`, `fr`, `pl`, `hi`, `he`, `it`,
  `es`, `ro`, `nl`, `sv`, `da`, `nb`, `pt`, `cs`, `sr`, `et`, `hu`, `fi`, `tr`,
  `mt`, `bg`, `uk`, `other`.

Any other string is an error: a profile the build cannot name is a provenance
mismatch, never a default. Building with a profile and querying with a different
one is not a valid comparison.

## TSV formats

`build` (`--format tsv`, the default):

```text
# sag2-bench build
# corpus: synthetic docs=200 words=60 seed=7
# fingerprint: synthetic:docs=200,words=60,seed=7
# profile: sag2-zh-v1
metric	repeat	value
wall_ms	warmup	167.126
documents	warmup	200
chunks	warmup	200
freq_keys	warmup	2008
index_bytes	warmup	376832
rss_peak_kib	warmup	59908
rss_hwm_growth_kib	warmup	54248
wall_ms	r1	56.237
...
wall_ms	r2	56.231
...
wall_ms	summary_n	2
wall_ms	summary_min	56.231
wall_ms	summary_median	56.234
wall_ms	summary_max	56.237
wall_ms	summary_mean	56.234
index: target/bench-probe/b/index/index.sqlite
DETERMINISM: OK (samples compared: 2; documents=200 chunks=200 freq_keys=2008 index_bytes=376832)
```

`#` lines are metadata; the body is `metric<TAB>repeat<TAB>value`, with
`repeat` ∈ `warmup | r1..rN | summary_*`. Everything after the header is machine
readable. The trailing `index:`/`DETERMINISM:` lines are for humans.

`query`:

```text
# qps: 393.537
qid	query	hops	p50_ms	p95_ms	retrieval_count	expansion_queries	judge_candidates	elapsed_ms
de-a	leuchtturm schimmert	3.000	2.392	6.383	4.000	40.000	26.000	3.333
...
mean	-	2.667	1.570	4.521	3.722	28.167	19.583	2.028
```

`--queries` expects `qid<TAB>query`; `#` comments and blank lines are skipped.

`recall`:

```text
scope	ranked	n	R@1	R@2	R@5	R@10	MRR@10
total	fused	12	0.291667	0.416667	0.638889	0.777778	0.833333
total	baseline	12	0.291667	0.416667	0.638889	0.777778	0.833333
```

`--qrels` expects `qid<TAB>query<TAB>docid[,docid...][<TAB>lang]`; with
`--match title` the third column holds exact titles separated by `|`.

## Against a real corpus

```bash
# 1. index it once, keeping the index for the query phases
target/release/sag2-bench build \
  --input data/pud/corpus --repeat 3 --keep \
  --output target/bench/pud --format tsv

# 2. the same qrels over two query modes
target/release/sag2-bench query \
  --index target/bench/pud/index/index.sqlite \
  --queries data/pud/queries.tsv --max-hops 2 --repeat 5 --format tsv
target/release/sag2-bench recall \
  --index target/bench/pud/index/index.sqlite \
  --qrels data/pud/qrels.tsv --k 1,5,10 --max-hops 0 --format tsv
```

Use `--input golden/sources` (directory loader, fingerprint identical to
`sag2-cli build`) when you want the same bytes the CLI builds, and `--synthetic`
when you want a corpus whose size you control. Recall cutoffs above `--max-hops 0`
pull in candidates your qrels never saw, so only compare `R@k` runs that share
`--max-hops`.

## A/B: two revisions on one machine

```bash
bash crates/sag2-bench/ab.sh 78bfdf9 5d7b6c6   # target/bench-ab/<base12>..<head12>/report.md
bash crates/sag2-bench/ab.sh 5d7b6c6 5d7b6c6   # the same revision twice = the noise band
```

The script refuses a dirty tree (two committed states are the point; untracked
`target/`, `vendor/` and `.cargo/` artifacts only warn), adds one detached
worktree per revision under `target/bench-ab/` with its own
`CARGO_TARGET_DIR`, then gives each worktree a harness and builds both offline
in release mode before running one identical command matrix against each binary.
Worktrees are re-created on every run, so a re-run is idempotent.

**Each side is measured with the harness its revision ships.** A revision that
contains `crates/sag2-bench/Cargo.toml` keeps its own crate; the invoking
checkout's crate is copied in only for a revision that predates the crate (with
its workspace member line inserted — verified, because a silent miss would build
another crate). This matters for pairs that change a public API the harness
uses: the L1 index-health commit added `IndexOptions::force`, so head's harness
cannot compile against base's library (`E0560`) and a copy-everywhere rule would
make the pair unmeasurable. It is also the honest comparison — each side runs the
code it ships, and a harness difference that is inactive in the measured argv
(build-only flags) cannot move a query number. When the two harnesses differ,
the report still compares like for like only if the differing option is not in
the command matrix; check `git diff <base> <head> -- crates/sag2-bench/src`
before trusting a delta.

Every input path handed to a binary is absolute and points into that revision's
own worktree (`WT/golden/sources`, `WT/crates/sag2-bench/fixtures/…`), so a
relative path can never read the invoking checkout's corpus by accident.

**Evidence is keyed by the pair, not by a revision.** Each pair writes its own
directory and never touches another pair's:

```text
target/bench-ab/<base12>..<head12>/
  report.md         the comparison table for this pair
  base/{raw,flat}   base side: one TSV per invocation + flattened groups
  head/{raw,flat}   head side, same shape
```

That is what makes a `<rev> <rev>` self-comparison safe next to a run whose head
is the same revision: the two runs share a revision but never an output
directory. `base/raw` is listed nowhere else, so the head side of a finished
report survives later runs.

The report has one table per workload with `base | head | delta | delta% |
noise`:

- Every build table also names the `index_workers` count its side resolved.
  The command matrix pins no worker count, so it follows each revision's
  default; without that line a pair straddling a change to the default shows a
  multi-fold `wall_ms` delta with nothing beside it saying why. The count is an
  input, not a measurement, so it is printed above the table rather than as a
  row with a meaningless delta.

- `base`/`head` are the median of the samples of that revision. A build
  invocation is `--repeat 3` = one warmup build + **two** measured builds, so a
  build median is the midpoint of two samples (a range, not a spread); a query
  invocation is one warmup pass + three measured passes per query, and the whole
  command runs three times because QPS is a single aggregate per invocation.
- `delta` is `head − base`; `delta%` is relative to base.
- `noise` is each revision's min–max and `(max−min)/median` as a band. The band
  used for judging is the larger of the two revisions'.

**Reading it:** if `|delta%|` is inside the band, the cell says `(noise)` and
there is no result — the two revisions differ by less than the machine differs
from itself. A `(head 5d7b6c6, head 5d7b6c6)` self-comparison is the only honest
calibration of that band; run it before believing any win.

One metric cannot be judged this way: `rss_peak_kib` is a high-water mark, so it
never decreases inside a process and repeats cannot spread it. Read its delta as
a single observation and quantify the cross-process spread with the
self-comparison.

**Failures are loud.** A metric that one side never produced is printed as a
`MISSING` row and the run exits `6`; a side that produced no output file at all
exits `5` naming the file. The report is assembled in `report.md.partial` and
renamed into place only when the last table is in, so a mid-run failure leaves a
`**FAILED**` marker at `report.md` instead of a plausible-looking partial table.
Exit codes: `2` dirty tree / bad usage, `3` cargo build failed, `4` worktree
preparation failed, `5` a benchmark command failed or its output is incomplete,
`6` a metric had no sample on one side.

## Reproduce

```bash
cargo test --offline -p sag2-bench          # metric maths, recall fixture, determinism
bash crates/sag2-bench/ab.sh <base> <head>  # numbers in target/bench-ab/<base12>..<head12>/report.md
# the CI gate's own command, locally (`--offline` where the registry is vendored):
cargo build --release --offline -p sag2-bench
target/release/sag2-bench build \
  --synthetic docs=2000,words=400,seed=7 --output target/bench-ci --repeat 3 \
  > target/bench-ci.tsv 2> target/bench-ci.err
```
