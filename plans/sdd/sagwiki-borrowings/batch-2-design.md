# Batch 2 design notes — B1/B2/B9/B10–B13/B15/B7/B8/B19/B20/B18

Authority: `reviews/2026-12-03-sagwiki-vs-sag2rs/slice-4-bm25-query.md` (S4-2, S4-5, S4-6),
`slice-5-expansion-jev.md` (S5-3, S5-4, S5-5, S5-6, S5-7, S5-9), `slice-6-index-pipeline.md`
(S6-3, S6-4), `slice-2-chunking.md` (S2-8), `slice-7-surfaces-agent.md` (S7-3, S7-4, S7-9).
Every item is `opt-in`; the default `Sag2ZhV1` + `Lexical` path must stay byte-identical.

## Wave 2a — retrieval shape and index swap (parallel, disjoint files)

### B9 — per-file ranking + stable pagination (S4-6)
New entry point beside `CorpusIndex::retrieve`: one row per document (best chunk by `(score,id)`),
`ORDER BY score,id LIMIT/OFFSET`, return `(rows, {total, page, page_size})`. SQL uses
`row_number() OVER (PARTITION BY document_id ORDER BY score,id) = 1` and
`sag_bm25(chunk_fts,?,2,2,1)` with the base blob. Reuse `Session` snapshot + `Materializer` bodies.
Policy: stale/deleted files — either drop and adjust `total` (W) or refuse with `SourceChanged`
(R contentless contract). Pick one explicitly, document it, test it.
Acceptance: one row per file on a fixture with several chunks/file; equal scores keep id order;
page clamps; `total` is distinct documents in scope; default `retrieve` untouched.

### B1 — scope/path retrieval (S4-5 + S5-7)
Resolution: paths/dirs/file references -> document ids once, cached; empty/`covers every document`
means no filter. SQL: add
`AND (?N IS NULL OR +rowid IN (SELECT id FROM chunks WHERE document_id IN (SELECT value FROM json_each(?N))))`
before `ORDER BY ... LIMIT`, in both the base and pruned statements and in `has_match`; keep
`BASE_SQL`/`PRUNE_NEEDLE` text byte-exact. `RankKey` gains a scope identity (sorted id vector hash).
`RankRequest` carries `Option<Arc<[i64]>>` (or similar). Statistics: W keeps corpus-wide `df`;
R's scoped view is a separate decision — for parity, keep corpus-wide statistics and scope only the
candidate set (document it). Expansion: every hop keeps the scope (`all_hops_keep_scope` intent).
CLI: `--path` repeatable, `--exclude` relative glob, file reference; resolution maps `source_files.path`.
Acceptance: scoped result ids equal full-search ids filtered by the resolved document set; scores equal
unscoped scores; default `None` leaves SQL/results untouched; exclude glob; a directory prefix; a file.

### B2 — atomic rebuild-and-swap (S6-4)
Build into `.<name>.tmp-<pid>-<n>` beside the destination, then `rename(2)` over it. Opt-in mode
(`--swap` / a builder option); default in-place path unchanged. Decide and document the old-handle
contract: after rename an open handle keeps serving the old corpus (R's `IndexReplaced` does not fire
because the inode is unchanged). `data_version` identity check must be shown not to misclassify.
Cleanup temp on failure/crash (best effort). Not portable to Windows rename-over-open — document.
Acceptance: a reader opens the old index, a swap lands, the reader keeps answering the old corpus or
returns the documented typed verdict; a new open sees the new corpus; a failed build leaves the old
file intact; hot-journal is impossible for the destination during the build.

## Wave 2b — search/judge/CLI options (mostly `sag2/src` + CLI)

### B10 — product preset (S5-5)
`SearchOptions::product()`: `candidate_k=50`, `seed_k=10`, `max_hops=1`, `expansion_term_limit=20`,
`top_k=10`. `Default` stays P's values. `SearchResult::top(k)` (truncate only) and
`distinct_files(limit)` (first appearance order). Tests pin the values and that helpers never reorder.

### B11 — relevance-only final ranking (S5-6)
`FinalRanking { Dpp, Relevance }`, default `Dpp`; `Relevance` returns `ranked(retained)[:candidate_k]`
without `rank_dpp`. Keep `dpp.rs` and its tests. Test: default `ranked_ids` unchanged; Relevance is
judge order and is stable.

### B12 — oversized candidate skip (S5-3)
`Oversized { Error (default), Skip }` on `BatchedJudge`; on skip, omit the candidate, continue the
batch, record skipped ids on `RoundUsage`. Gate C-2 must not see a new non-empty field in default mode.
Test: one oversized + two normal; both scored, skipped id visible; default still errors.

### B13 — provider rejection bisect (S5-4)
`Transport` decorator: recognise question-count rejection (HTTP 400/413/422 + message phrases),
split the batch in half recursively, keep each half's `questions` subset, merge answers, count
attempts. Replay/journal path keeps one request per batch (opt-in decorator only).
Test with a mock transport: rejection then two accepted halves; merged answers equal a single
unrejected batch; no infinite split on a single-question rejection.

### B15 — CLI query cap (S5-9)
Refuse empty or >2000-character queries at the `search` command boundary, before index work.
Test both boundaries; library `search()` unchanged.

### B7 — directory input policy (S6-3)
Pure selector (new symbol next to `sag2_index::build`, e.g. `walk::select(root, policy)`): skip hidden
dirs at any depth; extension allow-list; `.gitignore`/`.sagignore` without requiring `.git`; an
unreadable rule file fails the build (never widens). CLI `build --input dir` uses it behind the default
(or a flag — decide: keep the current default corpus set unchanged, so opt-in first).
Test: hidden dir, extension gate, ignore file, unreadable ignore -> typed error; default fixture
fingerprint unchanged.

### B8 — line/column citations (S2-8)
Derived at read time: `line_column(characters, offset)` in `sag2-core`; hit formatting gains
`line:col` next to the char span. Never stored; no schema change. Test a fixture with known offsets.

### B19 — `--json` (S7-3)
`--json` on `search`: `document_id`, `title`, scores, `path`, `start_char`, `end_char`,
`source_files.sha256`, plus derived line/col labelled as derived. Floats via `sag2-json` `py_repr`.
Test the key set/shape and float representation; text output untouched.

### B20 — `Source` type (S7-4)
New `sag2/src/source.rs`: `{source_id, path, version, start_char, end_char, content}`; id = hash of
`path:version:start-end` (pick and document one range-normalisation rule). Read through the
sha256-verified source path. Test: same passage twice -> same id; a version change -> new id;
`content` round-trips.

## Wave 2c — measure
### B18 — cached materialised hits (S4-2)
Measure first (bench replay with/without). If positive, add a lazily filled `hits` slot on `Ranked`
bounded by a byte/entry budget; contentless indexes keep the per-query source read + `SourceChanged`.
If not measurable, record the decision and do not ship. `[INFERRED]` memory risk: up to
`cache_entries x workers` (2048) bodies.

## Merge order
`B9 -> B1` (shared SQL), `B2` independent, `B10 -> B11`, `B12`, `B13`, then CLI items. `Cargo.lock`
only if a dependency is added (none expected).
