---
report_kind: qc
reviewer: qc-specialist
reviewer_index: 2
plan_id: "sagwiki-borrowings"
verdict: "Approve"
generated_at: "2026-12-03T22:05:00+08:00"
---

# Code Review Report

## Reviewer Metadata
- Reviewer: @qc-specialist (single-seat wave 2a review; `qc-specialist-2` slot/focus as dispatched)
- Runtime Agent ID: qc-specialist (Wave2aQc)
- Runtime Model: deepseek/deepseek-flash
- Review Perspective: architecture coherence and maintainability risk; correctness/contracts/parameter binding of the changed SQL and swap paths
- Report Timestamp: 2026-12-03T22:05:00+08:00

## Scope
- Changed scope: wave 2a of `sagwiki-borrowings` — B9 `9180c59` (`search_files_page`, `SearchPagination`, `FILES_TOTAL_SQL`/`FILES_PAGE_SQL`), B1 `800a38c` (`scope.rs`, the six scoped SQL statements, `RankKey`/`RankRequest` scope, expansion/name-repair retention, CLI `--path`/`--exclude`), B2 `e45e1fe` (`build_swap`/`build_swap_with`, `open_swap`, hot-journal/WAL handling, CLI `build --swap`), plus the merge commits `526b05d`/`697e069`, and the new tests `files_page.rs`, `scope.rs`, `build_swap.rs`, `search_oracle.rs`, `build_search.rs`.
- Reused evidence: PM-verified `scope` 11/11, `files_page` 6/6, `search_oracle` 10/10, CLI bin 28/28, `build_swap` 7/7; agent-run `hot_journal` 8/8, `index_replaced` 4/4 (recorded in `plans/sdd/sagwiki-borrowings/progress.md`). Not re-run by this seat.
- plan_id: `sagwiki-borrowings`
- Review range / Diff basis: `043b5b9..697e069` (B9 `9180c59`, B1 `800a38c`, B2 `e45e1fe`, merges `526b05d`/`697e069`)
- Working branch (verified): `feat/sagwiki-borrowings` @ `697e069` (`git branch --show-current`)
- Review cwd (verified): `/home/pop/AI/code/sag2/sag2-rs.worktrees/fix-audit-integrate` (`git rev-parse --show-toplevel`)
- Files reviewed: 25 changed files (diff), 15 of them also read beyond the hunk; reference `SAG-Wiki/core/src/store.rs:2635-2702,2888-2917`; design `batch-2-design.md`; ledger `progress.md`.
- Analysis methods: `git show`/`git diff`, read, grep, dual-path comparison against the W reference; no test/build/lint/install run.

## Check Disposition
| # | Question (abridged) | Answer from source |
|---|---|---|
| 1 | B9 window/total/page/score | `FILES_PAGE_SQL` materialises `matched`, reduces by `row_number() OVER (PARTITION BY document_id ORDER BY score,id)=1`, then `ORDER BY score,id LIMIT ? OFFSET ?`; binds are `stats, expression, excluded, limit, offset` in that order (`pool.rs:872-925`). `FILES_TOTAL_SQL` is `COUNT(DISTINCT c.document_id)` over the same MATCH/excluded predicate. `page_size` is clamped to ≥1, `page` to `1..=ceil(total/page_size)`; `total=0` short-circuits to `(empty, {0,1,size})`. A page row's score is the best chunk's raw `sag_bm25` with the corpus-wide stats blob (`shared.stats(expression, …)`, unscoped), matching `retrieve`; `files_page.rs:133-145` compares against the unfiltered chunk ranking. |
| 2 | B9 stale-file policy | Refuse (`SourceChanged`/`SourceIo`/`SourcePath`) instead of W's drop-and-adjust: W saturating-subtracts skipped rows from `total`; sag2 materialises only the current page's rows and errors on a stale one. Policy choice matches design ("pick one explicitly"). Wording caveat → F-003. |
| 3 | B1 base/pruned bind order | Base: `stats, expr, excluded, scope(?4), limit(?5)`; pruned: `stats, expr, excluded, subset(?4), scope(?5), limit(?6)`. `run_query`'s `(subset, scope)` match arms bind exactly those orders (`retrieve.rs:595-612`). Scope predicate sits before `ORDER BY score,rowid LIMIT` in both (`retrieve.rs:644-671`). |
| 4 | B1 has_match / expansion / files binds | `HAS_MATCH_SCOPED_SQL` binds `expr, excluded, scope(?3)` twice (`pool.rs:65-67`, `pool.rs:985-993`). Expansion builds one `RankRequest` per hop with `with_scope`, and every per-term `retrieve_rows`, `has_match_in`, and `repair_names_in` carries the same `scope_json` (`expand.rs:790-930`) — no hop can select outside the scope. Files total binds `expr, excluded, scope`; files page binds `stats, expr, excluded, scope(?4), limit, offset` with the predicate inside the `matched` CTE. |
| 5 | B1 cache key / empty vs covering | `ScopeKey` is `PartialEq/Eq` over sorted, de-duplicated, `\`→`/`-normalised `Vec<String>` (content equality, `scope.rs:45-75`); `RankKey` carries `Option<Arc<[i64]>>`, whose Eq/Hash is content, so a scoped and its unscoped twin can never share a cache entry (`retrieve.rs:215-235`). `resolve` returns `None` (no filter) only when the selection covers every `source_files` row; an unmatched path/glob stays `Some([])`, encoded as `[]` so `+rowid IN (SELECT … json_each(?))` is false → zero hits, not an error (`scope.rs:155-174`; `tests/scope.rs:176-191,224-229`). |
| 6 | B1 materialised refusal / glob / CLI defaults | `source_files()` probes `sqlite_master` and returns `ScopeUnsupported` when the table is absent (`pool.rs:932-956`), exercised by `tests/scope.rs:256-264`. Excludes use `Pattern::matches_with` with `require_literal_separator: true`: `*`/`?` stay within a component, `**` crosses (`scope.rs:140-151`; tests `a/*.md`, `a/**`, `**/two.md`). Default `--path`/`--exclude` are empty → `resolve_scope` returns `None` before any DB access → `retrieve_scoped(None)` uses `BASE_SQL` verbatim; `options.rs:255-266` asserts the whole `SearchOptions` including `scope: None`. |
| 7 | B1 BASE_SQL / PRUNE_NEEDLE parity | Neither constant appears in the range's diff; `BASE_SQL` is still the reference text and `PRUNE_NEEDLE` occurs exactly once (`retrieve.rs:1054-1062`). Default results ride on the PM-verified `search_oracle` 10/10 and the untouched unscoped branch (`Reader::rank` uses `BASE_SQL` when `scope.is_none()`). |
| 8 | B2 rename / temp / failure | Build at `.<name>.tmp-<pid>-<n>` beside the destination (process-wide `AtomicU64` + `exists()` skip), remove the temporary's `-journal`, then one `fs::rename`; any build error or rename error routes through `discard_swap` (`build.rs:815-905`). Destination is never opened for writing; tests pin byte-identical old artifact mid-build and after a failed swap, temp/journal leftovers empty, and fresh-build byte determinism (`build_swap.rs:170-340`). |
| 9 | B2 hot journal / WAL / old-cold handle / POSIX | A hot journal beside the destination falls back to the in-place `build_with` (only a writable open can roll it back) and `refuse_wal` runs on the destination before any temp is built (`build.rs:790-820`); `build_with` re-checks WAL on the temp. A warmed handle holds descriptors on the old inode → old corpus, epoch cannot move, no `IndexReplaced`; a cold builder handle refuses with `IndexReplaced{fingerprint}` instead of mixing statistics (`pool.rs:553-600`; `build_swap.rs:110-168`). Rename-over-open and symlink-entry behavior are documented POSIX-only limitations; a rename failure is the typed `BuildError::Swap` with the destination untouched. |

## Findings

### 🔴 Critical
_None._

### 🟡 Warning
_None._

### 🟢 Suggestion
- **F-001** The four scoped statements are derived with an unchecked `replacen` and hand-numbered placeholders, while the literal they search for is duplicated instead of reused. `scoped_base_sql`/`scoped_pruned_sql` search for the same text as the private `PRUNE_NEEDLE` (`retrieve.rs:27,644-671`) and insert `?4`/`?5`/`?5`/`?6`; `scoped_files_page_sql` searches `"), ranked AS ("` (`retrieve.rs:690-700`). Nothing asserts that a substitution occurred or that the placeholder count matches the bind list — only the behavioral integration tests do. Fix: search with one shared const and add unit assertions that each derived text contains its predicate and has exactly the expected parameter count; a future base-text edit would then fail a focused test instead of returning the un-rewritten statement.
  - Verification: git-diff/read anchor — `retrieve.rs:27,632-700`; the only SQL-shape unit test is `pruning_rewrites_only_the_expected_fragment` (`retrieve.rs:1054-1062`), which covers `BASE_SQL`/`PRUNE_NEEDLE` only.
  - Expected vs observed: expected a base-text change to fail a unit test naming the scoped statement; observed the scoped builders would silently return the un-rewritten text, so every scoped query then fails at bind with an opaque rusqlite parameter-count error (5 binds vs 4 slots) rather than a clear failure.

- **F-002** An absolute `--path` cannot match an absolute stored path. `normalise_path` strips the `source_dir` prefix from an absolute request (`scope.rs:78-100`), but `resolve` compares the result to `source_files.path` as stored (`scope.rs:127-174`). The directory corpus loader stores source-root-relative paths (`corpus.rs:155-174`), but the JSONL loader stores the row's `path` verbatim (`corpus.rs:100-103`), so a valid contentless index built from a JSONL corpus with absolute paths has absolute `source_files.path` values; `--path /root/a.md` becomes `a.md`, `path_within("/root/a.md", "a.md")` is false, and the scope silently becomes empty. The module doc's rule "a value matches a stored path equal to it" (`scope.rs:8-14`) therefore does not hold for that input shape. Fix: match the request both as given and source-root-relative (or reduce only when the path map is relative), and add one JSONL-absolute fixture test.
  - Verification: read/grep anchor — `scope.rs:78-100,127-174`; `crates/sag2-cli/src/corpus.rs:100-103,155-174`; W reference `core/src/store.rs:2888-2917` compares `d.path` without stripping a root.
  - Expected vs observed: expected `--path <stored absolute path>` to select that document; observed a relative rewrite that matches no stored row → zero hits with no error. Confidence Medium: absolute paths are accepted by the JSONL loader, but the wave's fixtures use relative directory builds.

- **F-003** The `search_files_page` stale-source doc reads as a per-call guarantee, but the refusal is per materialised page row. The doc says "a source file that is missing, unreadable or no longer hashes to `source_files.sha256` fails the call" without the page qualifier (`lib.rs:500-508`); only the rows selected by the page's `LIMIT/OFFSET` go through `materialize` (`pool.rs:877-925`), and the tests only exercise a stale file on the requested page (`files_page.rs:259-289`). Fix: qualify the sentence to "a source behind a row on the returned page", which is also what makes the following sentence (`total` still counts index documents) true.
  - Verification: read/grep anchor — `lib.rs:500-508`; `pool.rs:877-925` (page rows → `materializer.materialize`); `files_page.rs:259-289`.
  - Expected vs observed: expected the documented failure condition to match the evaluated set; observed a stale document that is not on the requested page leaves the call `Ok` while still counted in `total`.

### ⚪ Unconfirmed
_None._

## Source Trace
- Finding ID: F-001 — Source Type: git-diff|read|grep — Source Reference: `crates/sag2-index/src/retrieve.rs:27,632-700,1054-1062`. Confidence: High.
- Finding ID: F-002 — Source Type: read|grep — Source Reference: `crates/sag2-index/src/scope.rs:78-100,127-174`; `crates/sag2-cli/src/corpus.rs:100-103,155-174`; `SAG-Wiki/core/src/store.rs:2888-2917`. Confidence: Medium.
- Finding ID: F-003 — Source Type: read|grep — Source Reference: `crates/sag2-index/src/lib.rs:500-508`; `crates/sag2-index/src/pool.rs:877-925`; `crates/sag2-index/tests/files_page.rs:259-289`. Confidence: High.

## Summary
| Severity | Count |
|----------|-------|
| 🔴 Critical | 0 |
| 🟡 Warning | 0 |
| 🟢 Suggestion | 3 |
| ⚪ Unconfirmed | 0 |

**Verdict**: Approve
