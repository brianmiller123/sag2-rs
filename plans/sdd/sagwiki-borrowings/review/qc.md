---
report_kind: code-review
reviewer: qc-specialist
reviewer_index: 1
plan_id: "sagwiki-borrowings"
verdict: "Request Changes"
generated_at: "2026-12-03T21:36:33+08:00"
---

# Code Review Report

## Reviewer Metadata
- Reviewer: @qc-specialist
- Runtime Agent ID: qc-specialist (Batch1Qc)
- Runtime Model: deepseek/deepseek-flash
- Review Perspective: architecture coherence and maintainability risk; correctness/contracts of the changed hunks
- Report Timestamp: 2026-12-03T21:36:33+08:00

## Scope
- Changed scope: batch 1 of `sagwiki-borrowings` — production hunks and new tests in `crates/sag2-index/src/{build.rs,pool.rs,lib.rs,retrieve.rs}`, `crates/sag2-index/tests/bm25_canary.rs`, `crates/sag2/src/{search.rs,lib.rs}`, `crates/sag2/tests/search_oracle.rs`, `crates/sag2-cli/src/{options.rs,search.rs}`, `README.md`, `skills/sag2/**`, plus the one-line `SearchOptions.cancel` compile fixes in `crates/sag2-cli/src/verify/gate_c.rs` and `crates/sag2-bench/src/search_dump.rs`, and `crates/sag2-rank-sys/src/lib.rs` commentary.
- Reused evidence: PM-recorded `search_oracle` 9/9, `bm25_canary` 1/1, the six named build/pool contention/control tests, `token_cache` 2/2, `retrieve::tests` 6/6 and `options::tests` 3/3 — not re-run (read-only seat).
- plan_id: `sagwiki-borrowings`
- Review range / Diff basis: `680eece..71a931e` (batch 1 only)
- Working branch (verified): `feat/sagwiki-borrowings` @ `71a931e` (`git rev-parse HEAD`)
- Review cwd (verified): `/home/pop/AI/code/sag2/sag2-rs.worktrees/fix-audit-integrate` (`git rev-parse --show-toplevel`)
- Files reviewed: 18 assigned + directly affected interfaces (`open/forensics.rs`, `open/decide.rs`, `open.rs`, `sag2-cli/src/build.rs`, reference `SAG-Wiki/core/src/{text.rs,store.rs}`, `vendor/sag_rank.c`).
- Analysis methods: git diff `680eece..71a931e`, read, grep, dual-path comparison against the W/P references; no test/build/lint runs.

## High-Risk Question Disposition
| # | Question (abridged) | Answer from source | Finding |
|---|---|---|---|
| 1 | A7 pin vs contentless / missing-provenance / error precedence / deadlock | `inspect` reads only `sqlite_master`, `metadata` and `rust_index_metadata`, so contentless (`source_dir = Some`) and provenance-less indexes compare consistently (`None`/`None`); it holds no lock across hops, so no deadlock with pool readers. A replacement detected by a query still surfaces as `QueryError::IndexReplaced`; one detected at a boundary becomes `IndexChanged` — two shapes for one condition. A hot-journal file is returned by `inspect` as `Ok` with an empty identity, not as a pin error. | F-001, F-003 |
| 2 | `SearchError::Cancelled` propagation | The CLI never installs a token (library-only, by plan D4); if it did, `run` returns `Err(String)` and `main` exits 3 after the fixed header lines — no candidate/partial result is printed. The async wrapper returns `AsyncError::Search(SearchError::Cancelled)`, no panic; `AsyncError::Cancelled` means the blocking task was aborted instead. | F-006 |
| 3 | A4 cancellation state / CLI surfacing | Early errors drop the `Transaction` → `ROLLBACK`; `chunks`/`chunk_fts`/`index_statistics` DDL and rows are inside the transaction, and TRUNCATE-mode rollback truncates the journal. No temp file exists in batch 1 (B2 is batch 2). A fresh path, cancelled after open, is left as a valid SQLite file with the pre-transaction `metadata` DDL and no rows; the §3.4 decision table still returns `Build` for it. The CLI cannot produce `Cancelled`: `sag2-cli build` calls `CorpusIndex::open`, which uses the uncontrolled `build`; exit-3 mapping is untested because unreachable. | none |
| 4 | A1 busy_timeout masking an expected immediate `SQLITE_BUSY` | `rg -n "database is locked|SQLITE_BUSY|BEGIN EXCLUSIVE|BEGIN IMMEDIATE"` finds only the new contention tests and comments; no existing test or documented contract expects an immediate busy failure. The wait is the intended change; the pin path does not use it (see Q1). | F-001 |
| 5 | A3 accounting vs reference, eviction order, mutex | `entry_bytes` is byte-for-byte the reference's (`SAG-Wiki/core/src/text.rs:39-41`); bypass threshold `> 8192` and byte budget `8 MiB` match. Eviction is FIFO; the reference's hit path move-to-end/`swap_remove_index(0)` is not FIFO, but eviction order never reaches output, so parity of order is not required. The cache mutex is released before `tokenize_with_segmenter` (lib.rs:322-347). Map/key overhead is omitted but count is capped at 8192, so the bound stays meaningful. | none |
| 6 | A5 `from_ne_bytes` validation / LE callers | Length must be a multiple of 8 before decode (retrieve.rs:450-452); `decode_idfs` is the only decoder (also used by pool.rs:708); the C writer `memcpy`s native `double`s (sag_rank.c:117) and W decodes `from_ne_bytes` (store.rs:2951); no other consumer assumes LE (verify `values.rs` decodes the golden's packed scores, not the stats blob). | F-005 (test only) |
| 7 | A9 move identity (`--help`, error order, dict resolution) | Base `680eece` and new `options::SearchRequest` scan in the same order, consume values the same way, return the same messages, print `USAGE` on `--help` at the same point, and resolve `--dict-dir`/`SAG2_DICT_DIR` identically through `recorded_dictionary_dir`; output formatting is unchanged. | none |
| 8 | A6/A8 docs vs code | README citation/bilingual guidance matches the printed `doc=`/title and the "passages are data" rule; the skill's flag table matches USAGE and the limits/defaults. One claim is false: `SAG2_DICT_DIR` is not refused for dictionary-free profiles. | F-002 |

## Findings

### 🔴 Critical
_None._

### 🟡 Warning
- **F-001** — A7's generation pin re-reads the index over a fresh read-only connection **without** the 5 s busy timeout that A1 installs on every pool reader, so a concurrent in-place rebuild's commit lock makes a valid, unchanged index fail as `SearchError::IndexChanged` ("the index changed while the search was running") — even at search start, before any query ran. -> Put the same 5 s timeout on the `inspect`/`read_index_facts` connection (or read the identity through the pool's reader), and reserve `IndexChanged` for an actual identity mismatch rather than any `inspect`/SQLite error.
  - Verification: diff/read/grep anchor — `crates/sag2/src/search.rs:468,478,506,526,665` (`Generation::pin`/`verify` → `sag2_index::inspect` per hop and at the end); `crates/sag2-index/src/open/forensics.rs:562,572-573` (`inspect` → `read_index_facts`, `Connection::open_with_flags(..., SQLITE_OPEN_READ_ONLY)` then `sqlite_master`/`metadata` queries, no `busy_timeout`); `rg -n busy_timeout crates/` shows only build.rs:377 and pool.rs:567; `inspect` errors are collapsed by `map_err(|_| SearchError::IndexChanged)` at search.rs:468.
  - Expected vs observed: expected a search rejected while another process holds the write lock to wait (pool.rs:564-567, A1's stated contract) or surface the lock; observed it reports the file as changed immediately under `SQLITE_BUSY`, killing an otherwise valid search.

- **F-002** — The new agent skill overclaims the ambient dictionary behaviour: `skills/sag2/references/parameters.md:53-54` says "A `--dict-dir` (or `SAG2_DICT_DIR`) passed to a dictionary-free profile is refused with `AnalysisError::DictionaryUnused`, not ignored", but only the explicit flag is refused; the environment variable is never read for such a profile. -> Reword to: an explicit `--dict-dir` is refused with `DictionaryUnused`; `SAG2_DICT_DIR` is consulted only for a dictionary-segmenting profile and is otherwise ignored.
  - Verification: read anchor — `crates/sag2-cli/src/options.rs:35-43` returns before reading the environment when `profile.dictionary_language()` is `None` (its own doc comment at :29-32 says "silently dropped for every other profile"); `crates/sag2-core/src/analysis.rs:252-259` makes `Sag2ZhV1`/`Ko`/`Th`/`De` dictionary-free; `DictionaryUnused` is only produced by `DictionaryAnalysis::resolve` when given a directory (analysis.rs:710, segment/mod.rs:63).
  - Expected vs observed: documented behaviour "refused with `DictionaryUnused`, not ignored" vs actual "environment variable ignored without a diagnostic".

### 🟢 Suggestion
- **F-003** — `Generation`'s contract text claims it "carries the facts the reader pool compares" and that the search "refuses what the pool would refuse", but it compares only `signature` + `rust_index_metadata`; the pool's `IndexIdentity` also compares `index_statistics.data`, and `inspect` returns a hot-journal file as `Ok` with an empty identity (so the comment's "a file that cannot be read as an index at all is reported as IndexChanged" is false for that case). -> Either compare the statistics row (e.g. `SELECT data FROM index_statistics WHERE signature=?`) like the pool does, or narrow the comment to the two facts actually compared and state the hot-journal behaviour.
  - Verification: read anchors — `crates/sag2/src/search.rs:449-464,468,478-483`; `crates/sag2-index/src/open.rs:177-184,268-274` (`IndexIdentity` includes `statistics`); `crates/sag2-index/src/open/forensics.rs:552-559` (hot journal returned as `Ok(ExistingIndex { hot_journal: Some, ..Default::default() })`).
  - Expected vs observed: claimed equivalence with the pool's identity check vs a narrower signature+provenance comparison (a same-signature statistics change from a stale caller-supplied fingerprint would be caught by the pool but not by the pin; the returned result stays internally consistent, so no mixing occurs).

- **F-004** — `crates/sag2-bench/src/search_dump.rs:1181-1194` classifies the two new `SearchError` variants through `_ => "other"`, so a cancelled or index-changed dump run is indistinguishable from an unknown failure class. -> Add explicit `SearchError::Cancelled => "cancelled"` / `SearchError::IndexChanged => "index_changed"` arms (impact is low because gate/bench call sites pass `cancel: None`).
  - Verification: read anchor — `search_dump.rs:1181-1194`; the added `cancel: None` at `search_dump.rs:653`.
  - Expected vs observed: a dump that names each failure class vs one that labels both new classes "other".

- **F-005** — A5's updated unit test re-encodes the fixture with `to_ne_bytes` and decodes with `from_ne_bytes`, so on every little-endian host it passes identically with the old `from_le_bytes`: it does not pin the native-order decision and cannot be shown red. (Plan A5 asked for a synthetic LE/BE block.) -> Keep the test as a round-trip/documentation anchor but state that the native-order contract is enforced only by the vendor comment, or add an explicit endian assertion/gated check.
  - Verification: read anchor — `crates/sag2-index/src/retrieve.rs:451-457,875-881`; W's writer `vendor/sag_rank.c:117` and reader `store.rs:2951`.
  - Expected vs observed: a regression defence that fails under the previous decoder vs a test that is order-agnostic on LE.

- **F-006** — Two different "cancelled" results exist in the async surface: `AsyncError::Cancelled` (JoinError/task abort) and `AsyncError::Search(SearchError::Cancelled)` (the `SearchOptions.cancel` token). A caller that trips the token and matches `AsyncError::Cancelled` will miss it. -> Document the distinction on `AsyncIndex::search`/the free `search`, or give the token path its own `AsyncError` shape.
  - Verification: read anchor — `crates/sag2/src/async_index.rs:68,115-116,323-360` (`task.await.map_err(|_| AsyncError::Cancelled)??`); `crates/sag2/src/search.rs:240-247`.
  - Expected vs observed: one cancellation concept per surface vs two error shapes with the same name.

- **F-007** — The plan names `plans/sdd/sagwiki-borrowings/progress.md` as the SDD state, but it still ends at "Batch 1 dispatched … Next: merge both tracks into `feat/sagwiki-borrowings`, one QC review" after both track merges landed, and records no per-task completion/seat/model/timestamp attribution. -> Update the ledger for the two merges and the batch-1 review state.
  - Verification: read anchor — `progress.md:1-14` vs `git log --oneline 680eece..71a931e` (both merge commits present) and the plan's Execution line.
  - Expected vs observed: state file reflecting the committed batch vs a pre-merge snapshot.

### ⚪ Unconfirmed
_None._

## Source Trace
- F-001: `git-diff|read|grep` — `crates/sag2/src/search.rs:468,478,506,526,665`; `crates/sag2-index/src/open/forensics.rs:562,572-573`; `crates/sag2-index/src/pool.rs:564-567`. Confidence: High.
- F-002: `read` — `skills/sag2/references/parameters.md:53-54`; `crates/sag2-cli/src/options.rs:29-43`; `crates/sag2-core/src/analysis.rs:252-259,710`. Confidence: High.
- F-003: `read` — `crates/sag2/src/search.rs:449-483`; `crates/sag2-index/src/open.rs:177-184,268-274`; `crates/sag2-index/src/open/forensics.rs:552-559`. Confidence: High (code); Medium (reachability of the statistics-only drift, which needs a caller-supplied stale fingerprint or a hand-edited row).
- F-004: `read` — `crates/sag2-bench/src/search_dump.rs:1181-1194,653`. Confidence: High.
- F-005: `read` — `crates/sag2-index/src/retrieve.rs:451-457,875-881`; plan A5 verification line. Confidence: High.
- F-006: `read` — `crates/sag2/src/async_index.rs:68,115-116,323-360`. Confidence: High.
- F-007: `read` — `plans/sdd/sagwiki-borrowings/progress.md`:1-14; `git log` range. Confidence: High.

## Summary
| Severity | Count |
|----------|-------|
| 🔴 Critical | 0 |
| 🟡 Warning | 2 |
| 🟢 Suggestion | 5 |
| ⚪ Unconfirmed | 0 |

**Verdict**: Request Changes
