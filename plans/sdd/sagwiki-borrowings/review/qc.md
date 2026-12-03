---
report_kind: code-review
reviewer: qc-specialist
reviewer_index: 1
plan_id: "sagwiki-borrowings"
verdict: "Approve"
generated_at: "2026-12-03T21:41:29+08:00"
---

# Code Review Report

## Reviewer Metadata
- Reviewer: @qc-specialist
- Runtime Agent ID: qc-specialist (Batch1Qc)
- Runtime Model: deepseek/deepseek-flash
- Review Perspective: architecture coherence and maintainability risk; correctness/contracts of the changed hunks
- Report Timestamp: 2026-12-03T21:41:29+08:00

## Scope
- Changed scope: batch 1 of `sagwiki-borrowings` — production hunks and new tests in `crates/sag2-index/src/{build.rs,pool.rs,lib.rs,retrieve.rs}`, `crates/sag2-index/tests/bm25_canary.rs`, `crates/sag2/src/{search.rs,lib.rs}`, `crates/sag2/tests/search_oracle.rs`, `crates/sag2-cli/src/{options.rs,search.rs}`, `README.md`, `skills/sag2/**`, plus the one-line `SearchOptions.cancel` compile fixes in `crates/sag2-cli/src/verify/gate_c.rs` and `crates/sag2-bench/src/search_dump.rs`, and `crates/sag2-rank-sys/src/lib.rs` commentary. Targeted re-review: the seven fix commits `a0227a9..8a621c5` against `71a931e`, i.e. the findings F-001..F-007 and their directly affected interfaces.
- Reused evidence: PM-recorded `search_oracle` 9/9, `bm25_canary` 1/1, the six named build/pool contention/control tests, `token_cache` 2/2, `retrieve::tests` 6/6 and `options::tests` 3/3 — not re-run (read-only seat). Post-merge the PM verified `an_inspected_index_waits_for_the_write_lock` 1/1 and `search_oracle` 9/9 at `e077c00`.
- plan_id: `sagwiki-borrowings`
- Review range / Diff basis: `680eece..71a931e` (batch 1); targeted re-review range `71a931e..e077c00` (fix delta)
- Working branch (verified): `feat/sagwiki-borrowings` @ `e077c00` (`git rev-parse HEAD`)
- Review cwd (verified): `/home/pop/AI/code/sag2/sag2-rs.worktrees/fix-audit-integrate` (`git rev-parse --show-toplevel`)
- Files reviewed: 18 assigned + directly affected interfaces (`open/forensics.rs`, `open/decide.rs`, `open.rs`, `sag2-cli/src/build.rs`, reference `SAG-Wiki/core/src/{text.rs,store.rs}`, `vendor/sag_rank.c`); re-review covered the 8 fix-delta files (`crates/sag2-index/src/{lib.rs,retrieve.rs,open/forensics.rs}`, `crates/sag2/src/{search.rs,async_index.rs}`, `crates/sag2-bench/src/search_dump.rs`, `skills/sag2/references/parameters.md`, `plans/sdd/sagwiki-borrowings/progress.md`).
- Analysis methods: git diff `680eece..71a931e` and `71a931e..e077c00`, read, grep, dual-path comparison against the W/P references; no test/build/lint runs.

## High-Risk Question Disposition
| # | Question (abridged) | Answer from source | Original finding |
|---|---|---|---|
| 1 | A7 pin vs contentless / missing-provenance / error precedence / deadlock | `inspect` reads only `sqlite_master`, `metadata` and `rust_index_metadata`, so contentless (`source_dir = Some`) and provenance-less indexes compare consistently (`None`/`None`); it holds no lock across hops, so no deadlock with pool readers. A replacement detected by a query still surfaces as `QueryError::IndexReplaced`; one detected at a boundary becomes `IndexChanged` — two shapes for one condition. A hot-journal file is returned by `inspect` as `Ok` with an empty identity, not as a pin error. | F-001, F-003 |
| 2 | `SearchError::Cancelled` propagation | The CLI never installs a token (library-only, by plan D4); if it did, `run` returns `Err(String)` and `main` exits 3 after the fixed header lines — no candidate/partial result is printed. The async wrapper returns `AsyncError::Search(SearchError::Cancelled)`, no panic; `AsyncError::Cancelled` means the blocking task was aborted instead. | F-006 |
| 3 | A4 cancellation state / CLI surfacing | Early errors drop the `Transaction` → `ROLLBACK`; `chunks`/`chunk_fts`/`index_statistics` DDL and rows are inside the transaction, and TRUNCATE-mode rollback truncates the journal. No temp file exists in batch 1 (B2 is batch 2). A fresh path, cancelled after open, is left as a valid SQLite file with the pre-transaction `metadata` DDL and no rows; the §3.4 decision table still returns `Build` for it. The CLI cannot produce `Cancelled`: `sag2-cli build` calls `CorpusIndex::open`, which uses the uncontrolled `build`; exit-3 mapping is untested because unreachable. | none |
| 4 | A1 busy_timeout masking an expected immediate `SQLITE_BUSY` | `rg -n "database is locked|SQLITE_BUSY|BEGIN EXCLUSIVE|BEGIN IMMEDIATE"` finds only the new contention tests and comments; no existing test or documented contract expects an immediate busy failure. The wait is the intended change; the pin path did not use it (F-001). | F-001 |
| 5 | A3 accounting vs reference, eviction order, mutex | `entry_bytes` is byte-for-byte the reference's (`SAG-Wiki/core/src/text.rs:39-41`); bypass threshold `> 8192` and byte budget `8 MiB` match. Eviction is FIFO; the reference's hit path move-to-end/`swap_remove_index(0)` is not FIFO, but eviction order never reaches output, so parity of order is not required. The cache mutex is released before `tokenize_with_segmenter` (lib.rs:322-347). Map/key overhead is omitted but count is capped at 8192, so the bound stays meaningful. | none |
| 6 | A5 `from_ne_bytes` validation / LE callers | Length must be a multiple of 8 before decode (retrieve.rs:450-452); `decode_idfs` is the only decoder (also used by pool.rs:708); the C writer `memcpy`s native `double`s (sag_rank.c:117) and W decodes `from_ne_bytes` (store.rs:2951); no other consumer assumes LE (verify `values.rs` decodes the golden's packed scores, not the stats blob). | F-005 (test only) |
| 7 | A9 move identity (`--help`, error order, dict resolution) | Base `680eece` and new `options::SearchRequest` scan in the same order, consume values the same way, return the same messages, print `USAGE` on `--help` at the same point, and resolve `--dict-dir`/`SAG2_DICT_DIR` identically through `recorded_dictionary_dir`; output formatting is unchanged. | none |
| 8 | A6/A8 docs vs code | README citation/bilingual guidance matches the printed `doc=`/title and the "passages are data" rule; the skill's flag table matches USAGE and the limits/defaults. One claim was false: `SAG2_DICT_DIR` is not refused for dictionary-free profiles (fixed in the skill; see Revalidation). | F-002 |

## Findings

### 🔴 Critical
_None._

### 🟡 Warning
_None — F-001 and F-002 closed by the fix delta (see ## Revalidation)._

### 🟢 Suggestion
_None — F-003..F-007 closed or PM-accepted by the fix delta (see ## Revalidation)._

### ⚪ Unconfirmed
_None._

## Revalidation (2026-12-03, range 71a931e..e077c00)

Source-only re-check of the seven fix commits (`a0227a9`..`8a621c5`, merged at `e077c00`) against `71a931e`; no test/build/lint was run. Each finding's original evidence channel was intact, so no `Unconfirmed` state applies.

| ID | Disposition | Source anchor |
|---|---|---|
| F-001 (W) | Resolved | `crates/sag2-index/src/open/forensics.rs:581` installs `busy_timeout(5 s)` immediately after the read-only open and before the first statement. `read_index_facts` (573-581) is the only SQLite connection inside `inspect` (538-568 return earlier for directory/non-regular/WAL/hot-journal), so no other inspect path lacks it. New test `crates/sag2-index/src/lib.rs:495-551` holds `BEGIN EXCLUSIVE` on a second connection (ready channel before `inspect`), asserts `inspect` returns `Ok` with a signature and that it waited ≥100 ms — it fails under the old code, which returned an immediate `SQLITE_BUSY`. |
| F-002 (W) | Resolved | `skills/sag2/references/parameters.md:53-55` now matches `crates/sag2-cli/src/options.rs:24-47` exactly: an explicit `--dict-dir` is returned before the environment is read and is refused later as `DictionaryUnused`; `SAG2_DICT_DIR` is read only after `profile.dictionary_language()?` (line 40), so it is consulted only for a dictionary-segmenting profile and ignored otherwise. |
| F-003 (S) | Resolved | `crates/sag2/src/search.rs:449-479` now states only the two facts the pin compares (`signature`, `rust_index_metadata`), names the pool's wider `IndexIdentity` (which also compares `index_statistics`, `crates/sag2-index/src/open.rs:177-184`), and documents the hot-journal case as an empty identity. This matches the code at `search.rs:475-486` and the hot-journal return at `forensics.rs:555-563`. |
| F-004 (S) | Resolved | `crates/sag2-bench/src/search_dump.rs:1194-1195` adds explicit `SearchError::Cancelled => "cancelled"` and `SearchError::IndexChanged => "index_changed"` arms before the `_ => "other"` fallback. |
| F-005 (S) | Resolved | `crates/sag2-index/src/retrieve.rs:875-881` keeps the round-trip but states it is order-agnostic on a little-endian host and that the native-order contract lives at the writer and reference reader, not in the assertion. The `W/core/src/store.rs` shorthand is the repo's existing notation (`build.rs:375`, `pool.rs:565`, `retrieve.rs:447`); the writer anchor `crates/sag2-rank-sys/vendor/sag_rank.c:117` is the native `memcpy`. |
| F-006 (S) | Resolved | `crates/sag2/src/async_index.rs:313-317` (method) and `353-357` (free function) document that a tripped `SearchOptions::cancel` token arrives as `AsyncError::Search(SearchError::Cancelled)` via `From<SearchError>` (`115-117`), while `AsyncError::Cancelled` is the join failure. Both intra-doc links resolve (`SearchOptions` is imported; `cancel` is `pub`). |
| F-007 (S) | Resolved (PM-owned) | `plans/sdd/sagwiki-borrowings/progress.md:1-47` now records both track merges with commit IDs, per-task attribution, the batch-1 QC verdict, the fix round, and the Batch 2 next step. |

No new findings in the fix delta. Out-of-delta note (not a finding, not counted): `README.md:565-568` still claims a `SAG2_DICT_DIR` value is refused for dictionary-free profiles; that text predates batch 1 (`173558ca`, untouched by `680eece..71a931e`) and is outside this re-review's delta, but it is the same overclaim F-002 fixed in the skill and may deserve a later doc pass.

## Source Trace
- Finding ID: F-001 — Source Type: git-diff|read|grep — Source Reference: `crates/sag2-index/src/open/forensics.rs:573-581`; `crates/sag2-index/src/lib.rs:495-551`. Confidence: High.
- Finding ID: F-002 — Source Type: read — Source Reference: `skills/sag2/references/parameters.md:53-55`; `crates/sag2-cli/src/options.rs:24-47`. Confidence: High.
- Finding ID: F-003 — Source Type: read|grep — Source Reference: `crates/sag2/src/search.rs:449-486`; `crates/sag2-index/src/open.rs:177-184`; `crates/sag2-index/src/open/forensics.rs:555-563`. Confidence: High.
- Finding ID: F-004 — Source Type: read — Source Reference: `crates/sag2-bench/src/search_dump.rs:1194-1195`. Confidence: High.
- Finding ID: F-005 — Source Type: read — Source Reference: `crates/sag2-index/src/retrieve.rs:875-881`; `crates/sag2-rank-sys/vendor/sag_rank.c:117`. Confidence: High.
- Finding ID: F-006 — Source Type: read — Source Reference: `crates/sag2/src/async_index.rs:115-117,313-317,353-357`. Confidence: High.
- Finding ID: F-007 — Source Type: read|git-log — Source Reference: `plans/sdd/sagwiki-borrowings/progress.md:1-47`. Confidence: High.
- Note: every closed finding carries its revalidation `Verification` (diff/read/grep anchor) and expected-vs-observed in the table above; no runtime command was executed by this seat.

## Summary
| Severity | Count |
|----------|-------|
| 🔴 Critical | 0 |
| 🟡 Warning | 0 |
| 🟢 Suggestion | 0 |
| ⚪ Unconfirmed | 0 |

**Verdict**: Approve
