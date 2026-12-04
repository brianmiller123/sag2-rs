# Progress — sagwiki-borrowings

Plan: `plans/2026-12-03-sagwiki-borrowings.md`
Source: `reviews/2026-12-03-sagwiki-vs-sag2rs/README.md` (A/B register)

## 2026-12-03 — start
- Recon: prior audit delivery `fix/audit-2026-11-24` @ `680eece` is clean and merge-ready (unpushed);
  `main` @ `92bfdcd` untouched. No `mstar` engine/store. Warm worktree targets reused.
- Branches: `feat/sagwiki-borrowings` (integration) from `680eece`;
  `feat/sagwiki-a` (track A, `fix-audit-t3`), `feat/sagwiki-b` (track B, `fix-audit-t2`).
- Plan committed (`8db1e03`); batch-2 design notes committed (`181aa1f`).

## 2026-12-03 — Batch 1 (A group), implementers
- Track A `feat/sagwiki-a` -> HEAD `de6c36b`, merged as `71a931e` (merge order A after B).
  - A1 `1320936` busy_timeout 5 s on build + reader connections (`build.rs`, `pool.rs`; contention tests 2).
  - A4 `9e26983` `build_with` progress/pause/cancel, `BuildControl`/`BuildHandle`/`BuildError::Cancelled`
    (`build.rs`, `lib.rs`; monotonic-progress, cancel-rollback, pause/resume, 1-vs-4 determinism tests).
  - A2 `e0f07bf` `sag_bm25` = built-in `bm25` canary incl. required-term and excluded ids
    (`tests/bm25_canary.rs`; red demo with a wrong weight, then green).
  - A3 `4624352` TokenCache 8 MiB byte budget + 8 KiB input bypass (`lib.rs`; 2 tests).
  - A5 `de6c36b` native-endian stats decode + write-side doc (`retrieve.rs`, `sag2-rank-sys/src/lib.rs`).
- Track B `feat/sagwiki-b` -> HEAD `b55be3d`, merged as `1d9ca5e`.
  - A7 `a34eca7` `CancelToken` + `SearchError::Cancelled`; generation pin via `inspect` per hop boundary
    + `SearchError::IndexChanged` (`search.rs`, tests; compile fixes in `gate_c.rs`, `search_dump.rs`).
  - A9 `e6d240a` shared `SearchRequest` in `options.rs`; `search::run` reduced to output.
  - A6 `5bb2d75` README bilingual-query + citation guidance (no code).
  - A8 `b55be3d` `skills/sag2/{SKILL.md,references/parameters.md}` + USAGE drift test.
- PM spot-checks (run): `search_oracle` 9/9 (5.8 s), `bm25_canary` 1/1, six named build/pool tests,
  `token_cache` 2/2, `retrieve::tests` 6/6, `options::tests` 3/3.

## 2026-12-03 — Batch 1 QC (single seat, inline mode)
- Report: `plans/sdd/sagwiki-borrowings/review/qc.md`; range `680eece..71a931e`.
- Verdict: **Request Changes** — Critical 0, Warning 2, Suggestion 5, Unconfirmed 0.
  - F-001 (W): generation pin's `inspect` connection lacks the 5 s busy timeout -> false `IndexChanged`
    during a concurrent commit.
  - F-002 (W): skill claims `SAG2_DICT_DIR` is refused for dictionary-free profiles; it is ignored.
  - F-003 (S): pin compares signature+provenance only; hot-journal inspects as empty identity.
  - F-004 (S): bench maps the new variants to "other".
  - F-005 (S): A5 round-trip test is order-agnostic on LE.
  - F-006 (S): two "cancelled" shapes in the async surface.
  - F-007 (S): this ledger was stale (fixed here).
- Fix round: `feat/sagwiki-fixes1` on `fix-audit-t1` from `71a931e` (one commit per finding).
  F-001/F-002 are blocking; F-003..F-006 fixed now; targeted re-review follows on the fix delta.

- Targeted re-review `Batch1QcRe`: **Approve** (all six findings resolved, 0 new; `qc.md` revalidated,
  committed `043b5b9`). Out-of-delta note: `README.md:565-568` still carries the old
  `SAG2_DICT_DIR` refusal claim (pre-existing) -> fix in a later doc pass.

## Batch 2 wave 2a
- B2 `e45e1fe` opt-in `build_swap`/`open_swap` + CLI `build --swap`; temp-sibling + rename;
  old-handle contract documented (open reader keeps the old inode; cold handle refuses `IndexReplaced`);
  hot-journal falls back to the in-place recovery path; POSIX-only. Merged `526b05d`.
  Tests: `build_swap` 7/7, `hot_journal` 8/8, `index_replaced` 4/4, CLI `build_search` 13/13 (agent run;
  PM re-ran `build_swap` 7/7).
- B9+B1 (`PerFileScope`) merged `697e069`: B9 `9180c59` one-row-per-file + `SearchPagination`
  (refuse-on-stale policy; W's drop-and-adjust rejected); B1 `800a38c` resolved scopes
  (`source_files` id sets, SQL predicate before LIMIT, scope in cache key/expansion, corpus-wide stats),
  CLI `--path`/`--exclude` behind the default unchanged; `glob 0.3` promoted from a transitive lock entry.
  PM-verified: `scope` 11/11, `files_page` 6/6, `search_oracle` 10/10, CLI bin 28/28.
- Follow-ups owed at delivery docs: CHANGELOG entries for B9/B1/B2; skill `parameters.md` should list
  `--path`/`--exclude`; README `SAG2_DICT_DIR` paragraph still stale.

## Next
- Wave 2a QC (`qc2.md`); wave 2b in flight: B12/B13 (judge) and B7/B20 (directory policy, `Source`).
  Remaining 2b: B10/B11/B15, B8/B19, B18 measure.

## Batch 2 — wave 2a QC and wave 2b
- `qc2.md`: **Approve** (0 warnings, 3 suggestions: scoped-SQL reminder, absolute `--path`,
  stale-source doc). Suggestions fixed `42e6787`/`55b59fd`/`bff23c3`, merged `0df5c0b`;
  `scope` 13/13, `files_page` 6/6, shape guards for the derived SQL.
- B12 `0dc70ba` oversized-candidate `Skip` (default `Error`) + `RoundUsage::skipped_ids`
  (not serialized; Gate C hand-built JSON unchanged); B13 `60b9df6` `BisectTransport` question-count
  bisect (opt-in, not wired to replay). Merged `dc4e82b`; `judge_policies` 7/7, oracle 10/10.
- B7 `0047b8c` `walk::select` opt-in (`build --walk-policy`): hidden dirs, extension gate,
  `.gitignore`/`.sagignore` fail-closed. B20 `c8ddc6d` `Source` citation type (sha256-of-passage id,
  verified source read). Merged `6cdf01b` (one additive conflict resolved: `SourceDocument` +
  `FILES_PAGE_NEEDLE`); `walk` 8/8, `source` 6/6, CLI `build_search` 14/14.
- Known limitation (pre-existing, disclosed): a JSONL corpus with verbatim absolute
  `source_files.path` resolves scopes now but materialisation still refuses it (`SourcePath`);
  B1 fixed the silent zero, not the stored-path shape.
- Wave 2b/2c QC pending; batch 2c in flight: B10/B11/B15/B19 and B8 + B18 measurement.

## Batch 2 completion
- B10 `de5eecb` `SearchOptions::product()` + `top`/`distinct_files`; B11 `9b93d4b`
  `FinalRanking::{Dpp,Relevance}`; B15 `f5a3490` 2000-code-point CLI cap (empty query stays legal,
  documented deviation); B19 `7d4c7ae` `--json` (py_repr floats, null source fields on materialised,
  `source_identity` SQL). Merged `d77d566`; merge conflicts resolved in `options.rs`/`search.rs`/
  `tests/build_search.rs` (both `--json` and `--with-line-columns` kept; one missing test brace).
  PM-verified: CLI `build_search` 19/19, CLI bin 32/32, oracle 15/15, rustfmt clean.
- Batch 2 is now complete on the integration branch; QC (`qc3.md`) and wave 3a
  (B3/B4/B6 chunk profiles, B5 per-file isolation) in flight.

## Batch 3 wave 3a + batch-2 QC fixes
- `qc3.md`: **Approve** (0 warnings, 5 suggestions). Fixes merged `6531d4e`:
  S-001 `568231e` JSON `line`/`column` under both flags; S-002 `b12cd7f` `Usage.skipped_ids`
  (Gate C/dump bytes unchanged); S-003 `aa5a678` bisect tradeoff doc; S-004 `8e6dfbc` skill flags;
  S-005 `bbbf057` contentless CLI citation test. PM-verified oracle 16/16, CLI bin 33/33,
  build_search 20/20 (pre-merge numbers; post-merge suites re-run at wave end).
- B5 `8a3f23c` merged `eaa5ccb`: `build_tolerant*` + `--skip-invalid` (directory only), typed
  `BuildIssue`, sorted, default fail-fast unchanged; `build::tests` 19/19, build_search 20/20.
- B3 `4ff5a74` tables/formulas, B4 `68b05af` bounded, B6 `a07c146` embedded resources, merged
  `9549db8`: `ChunkProfile` bitset in `IndexOptions`, signature `chunk_policy[...]`, default fixture
  pinned (`default_profile_keeps_the_pre_change_fixture`), `chunk` 25/25, profile/signature tests.
  Gap: no CLI flag for the chunk profile (library opt-in only) -> delivery follow-up.
- Wave 3b in flight: B21+B23 (read/grep + MCP), B24 (explore). Remaining: B22 (HTTP), B16 (incremental),
  delivery docs/CHANGELOG, final gates + acceptance.

## Wave 3b merges (agent surface + explore)
- B24 `d13d8cd` merged `abad114`: opt-in `explore` graph (side-car `<index>.explore.json`, profile terms,
  TF-IDF cosine, 5 edges, evidence cap; no schema change). `explore` 7/7, CLI explore 1/1.
- B3 compile break found during B21's work: `IndexOptions` literals at `search_oracle.rs`,
  `async_api.rs`, `expansion_words.rs` missed `chunk_profile`. Fixed `991efcf`, merged `312c468`;
  `search_oracle` 16/16, workspace `--all-targets` check clean.
- B21 `13d187f` + B23 `91c12fc` merged `a45e689`: `read`/`grep`/`list` tools, CLI subcommands,
  `sag2-mcp` JSON-RPC stdio server (`sag2_search/read/grep/list`, read-only). Merge conflicts resolved
  in `main.rs` (both command sets) and `pool.rs` (explore + source accessors; one missing brace).
  Post-merge: `tools` 9/9, `sag2-mcp` 9/9, `search_oracle` 16/16, `explore` 7/7, CLI bin 40/40,
  `build_search` 21/21.
- Known gaps recorded: `build` has no `--source-dir` (read/grep/MCP need a contentless index);
  MCP `search` is BM25 per-file; tool names carry the `sag2_` prefix.
- Wave 3c in flight: B22 (`sag2-server` HTTP API), B16 (incremental mode). Then the chunk-profile CLI
  flag, delivery docs/CHANGELOG, final gates and acceptance.

## Wave 3c merges
- B22 `4ab9eaf`/`9932c39` merged `56cc906`: `crates/sag2-server` (library + binary), read-only
  `POST /v1/search` (`fast` BM25 / `deep` judged, 409 without a judge), `GET /v1/status`,
  `GET /v1/folders`; std TCP + `httparse` + `serde_json` (no new downloads); materialised
  `paths`/`exclude` -> 400; loopback/no-auth assumption documented. Merge deduped the duplicate
  `source_files` accessor (tool version kept). `sag2-server` 10/10, `tools` 9/9, build_search 21/21.
- Build flags `ffd13fa`/`07627ce` merged `c680a93`: `build --chunk-profile` (tables/formulas/bounded/
  resources/structured/all; default unchanged) and `build --source-dir` (contentless CLI build so
  read/grep/list/MCP work). `build_search` 25/25, CLI bin 43/43, skill drift test green.
- B16 (incremental) still in flight; delivery docs/CHANGELOG and the final gates/QC/acceptance follow.

## B16, gates, final QC, B14 gap
- B16 `68fc6c8` merged `138f058`: `IndexOptions::incremental` (`contentless_delete=1` only in the opt-in
  DDL), stable `source_files.path` ids, `update_from_directory`/`sag2-cli update`, statistics + FTS
  `%_data` averages repair from `%_docsize`, one transaction. Merge conflicts resolved in
  `build.rs` (both flag sets; unified `source_dir`), `build_search.rs` (ours + B16's appended tests),
  README. Post-merge: `incremental` 8/8, `build_search` 27/27, CLI bin 43/43, workspace all-targets
  check clean.
- Delivery gates on `138f058`: A 221/221; B 0 failures; C 85/85 (242/242 payloads, 242/242 digests);
  D 0 failures.
- Changelog consolidated (`d7860e5`, merged `1a17114`); the audit found **B14 was never dispatched**
  (batch concurrency + retry total deadline) -> `feat/sagwiki-b14` in flight.
- `qc4.md`: **Request Changes** — W-001 `--incremental` silently reuses a non-deletable contentless
  index; S-001 update ignores the stored chunk profile; S-002 `--incremental`/`--source-dir` precedence;
  S-003 server deep is library-only; S-004 ledger. Fix round `feat/sagwiki-qc4fix` in flight.

## B14 and final gates
- B14 `4f63152` merged `1e1359e`: `with_concurrency` (order-preserving slot merge), `with_deadline`,
  `JudgeError::Deadline`, `HttpTransport::with_retry_total`/`JudgeConfig::retry_total` (600 s default),
  cancellation fan-out. Changelog `f7250fc` merged `8a65529`.
- QC4 fixes merged `bdb3c4c` (W-001 rebuild, stored chunk profile, flag conflict, server docs);
  post-merge: index lib 107/107, incremental 8/8, build_search 29/29, server 10/10, oracle 16/16.
- Final gates on `1e1359e`: A 221/221; B 0 failures; C 85/85 (242/242 payloads, 242/242 digests);
  D 0 failures.
- B14 QC `qc5.md`: **Approve** (0 warnings, 3 suggestions: stop dispatching after a failure, three
  missing tests, doc precision). Fix round `feat/sagwiki-b14-fix` in flight; acceptance follows.

## B8 / B18 result
- B8 `3c4dab6` merged `d2efd99`: `line_column` (1-based, code-point columns) + `Hit::line_column`
  + CLI `--with-line-columns` (fifth field; default line unchanged). `chunk` 12/12, `a_hit_cites` 1/1,
  CLI `build_search` 15/15.
- B18 **decision: not implemented** (measure-first per the report). Synthetic 2,000 docs / 2,000 chunks
  / 17.3 MB, "bab", 1,000 warm iterations: current p50 0.026/0.094/0.176 ms vs memo 0.0016/0.0092/0.0204 ms
  for limit 10/50/100 (88-94% win), but the memo body is 26 KB/132 KB/263 KB per entry and the cache holds
  2048 entries -> 51/257/514 MiB, no explicit global bound; absolute saving 0.03-0.16 ms.
  No code shipped; contentless would be excluded anyway. Evidence recorded here; no commit.

## Acceptance (2026-12-03)
- Final code head `3108cab`; docs head `c4fe8e5`; 98 commits from `680eece`.
- Gates: A 221/221; B 0 failures; C 85/85 (242/242 payloads, 242/242 digests); D 0 failures.
- QC: `qc` -> fixed/Approved; `qc2`/`qc3` Approve (suggestions fixed); `qc4` Request Changes -> fixed;
  `qc5` Approve (suggestions fixed). No open Critical/Warning.
- PM Acceptance: **Pass with recorded residuals** (`review/pm-acceptance.md`).
- B14 was found missing by the changelog audit and delivered (`4f63152` + QC5 fixes); B17 is a recorded
  decision (no service requirement); B18 measured and not adopted (51-514 MiB vs 0.03-0.16 ms).
- Delivery local only, merge-ready branch, no push; all worktrees clean; machine powered off.

## Delivery (2026-12-04)
- `main` fast-forwarded to `feat/sagwiki-borrowings` at the user's request; the 141-commit audit
  delivery it was built on comes along. Not pushed.
- All 32 local branches are contained in the merged head; worktrees left in place.
