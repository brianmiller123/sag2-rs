# Plan — SAG-Wiki V10 borrowings (A + B batches)

> **For agentic workers:** REQUIRED SUB-SKILL: `mstar-sdd`. Steps use checkbox (`- [ ]`) syntax.
> Execute on the assigned worktree only; never in the primary checkout.

**Plan id:** `sagwiki-borrowings`
**Status:** done (2026-12-03; final head `c4fe8e5`, code head `3108cab`; PM Acceptance **Pass with recorded residuals** — `plans/sdd/sagwiki-borrowings/review/pm-acceptance.md`)
**Source:** `reviews/2026-12-03-sagwiki-vs-sag2rs/README.md` (register A/B; slices 1–7 for detail; `pm-acceptance.md` for the spot-checks)
**Design authority:** `SAG2-Rust-移植设计.md`
**Reference (read-only, never modified):** `SAG-Benchmark/sag2` @ `bb7f827`
**Comparison subject (read-only):** `SAG-Wiki/core/src/sag2_v10.rs` @ `2f8399d` (the official product V10)
**Base:** `fix/audit-2026-11-24` @ `680eece` — the delivered audit delivery (superset of `main` @ `92bfdcd`)
**Execution:** no `mstar` engine or store in this workspace -> SDD is conversation-tracked; state is this file plus `plans/sdd/sagwiki-borrowings/progress.md`.

## specify

**Goal.** Implement the comparison's `A` (parity-`none`, engineering-only) and `B` (`opt-in`, product capability) register on one merge-ready branch. Default certification bytes — `Profile::Sag2ZhV1` + `QueryMode::Lexical` — must not move. `C` (`break`) and `D` (research-only) are excluded.

**Success criteria.**
1. Every in-scope item maps to a completed task or to a recorded decision with evidence (A1–A9, B1–B16, B18–B24; B17 decision per §clarify D5).
2. Default pipeline unchanged: Gates A–D green in the sibling-checkout layout; no `sqlite_master`/`rust_index_metadata` drift.
3. Each merged batch has one independent QC review; PM acceptance spot-checks the load-bearing claims; consolidated acceptance report landed.
4. Commits on `feat/sagwiki-borrowings` only; local delivery, no push/merge to `origin`.
5. After the final report: every worktree clean, no jobs running, then the machine is powered off (user instruction).

**Non-goals.** `C1`–`C5` on the default path; `D` items (read-only W store, byte-budget batch boundary, explore reuse research); `B17` (no confirmed watcher service requirement — source: report §建议落地顺序 item 4 and §D); pushing/merging; touching `SAG-Wiki`/`SAG-Benchmark`.

## clarify — decisions

| # | Decision | Source |
|---|---|---|
| D1 | Base is the delivered audit branch `fix/audit-2026-11-24` @ `680eece` (it contains the 2026-11-24 audit fixes and the P3 transport); `main` @ `92bfdcd` stays untouched. | prior plan `plans/fix-2026-11-24-audit.md` (Done 2026-12-03) |
| D2 | Local delivery only; no push, no merge to `origin`; feature branch stays merge-ready. | user 2026-11-24 convention; this plan |
| D3 | SDD without engine/store: conversation-tracked; per-batch QC by one reviewer; PM acceptance. | harness-core (no engine available) |
| D4 | `A4` delivers progress/cancel/control handle only; the byte-budget batch boundary is deferred as the report's `D` says. | report §D |
| D5 | `B17` (watcher service) is **not implemented**: the report lands it only with a confirmed service requirement, and none exists. Record the decision and the enabling work (`B2`, `B16`). | report §建议落地顺序 item 4 |
| D6 | `B16` (incremental mode) is implemented, on top of `B2`; it is the report's "parity-compatible incremental form" candidate when `B2` does not suffice. | report §依赖关系 |
| D7 | `B18` (materialised cache hits) is measured first; implement the `opt-in` only if the measurement shows a benefit, else record the decision. | report §D "B18 收益未测" |
| D8 | Toolchain: local `rustc 1.97.1`; keep MSRV 1.88; no new std API above 1.88; scoped tests per task; one full verification at the end (not per task). | prior plan constraints 3–4 |
| D9 | Commit subject suffix `(#sagwiki-<ID>)`; one commit per task or a coherent small group. | repo subject style (`(#fix-NNN)`) |
| D10 | Shutdown only when success criteria 1–5 are met. If a usage window ends first, leave the plan/progress accurate and do **not** power off. | user instruction; prior plan practice |
| D11 | Working agreements: `B19` `--json` uses `py_repr`-style floats as the report specifies; `B20` `Source` ids are content-stable; `B21`/`B23` share `B20` coordinates; `B22` reuses `B9`'s shaping. | report §B |

## Git layout

```
/home/pop/AI/code/sag2/sag2-rs                              main @92bfdcd            (never written)
/home/pop/AI/code/sag2/sag2-rs.worktrees/fix-audit-integrate feat/sagwiki-borrowings   integration  @680eece base
/home/pop/AI/code/sag2/sag2-rs.worktrees/fix-audit-t3        feat/sagwiki-a           track A (index/core)
/home/pop/AI/code/sag2/sag2-rs.worktrees/fix-audit-t2        feat/sagwiki-b           track B (cli/surfaces)
```

Track branches are cut from the then-current integration head per batch and merged back serially.
Merge order for shared files: `sag2-index/src/*` (A) -> `sag2-cli/*`/`sag2/src/*` (B); `Cargo.toml`/lock last.

## Global Constraints (verbatim in every brief)

1. **Sources.** Register + evidence: `reviews/2026-12-03-sagwiki-vs-sag2rs/README.md` and `slice-1..7-*.md`; W code `SAG-Wiki/core/src/sag2_v10.rs`; P reference `SAG-Benchmark/sag2` @ `bb7f827` — both read-only, never modified.
2. **Certification contract.** `Profile::Sag2ZhV1` + `QueryMode::Lexical` is byte-certified by Gates A–D. A change that moves default ranking bytes or the default schema is a defect.
3. **Scoped verification.** Run only the named affected tests and gates; no local full suite and no workspace-wide `cargo test` except the single final verification.
4. **Checkout discipline.** Edit and commit only in the assigned worktree on the assigned branch. Never write the primary checkout `sag2-rs` or another track's worktree. No push, no history rewrite. Commit identity: `pop <pop@pop.com>`.
5. **No shims, no placeholders.** No compatibility layers, `TODO`s, or scope creep. Documentation edits only where the brief lists a file.
6. **Tests.** Behaviour assertions only; no source-shape, wiring, wording, or constant-echo tests. A new regression defence should be shown red once where practical.
7. **Environment.** No global installs; no network beyond the crates mirror; never touch credentials or host config; gate commands from a worktree pass `--reference /home/pop/AI/code/sag2/SAG-Benchmark/sag2/scripts`.
8. **Evidence.** Every reported claim names the command and observed output; retained logs go to `plans/sdd/sagwiki-borrowings/evidence/`.
9. **Stop, don't improvise.** On a STOP condition, missing prerequisite, or a change that would move default bytes/public API beyond the brief: stop, write disk state, return `BLOCKED`/`NEEDS_CONTEXT`.

## Task board

Effort is agent-oriented (S/M/L). State: pending / in progress / complete / recorded.

### Batch 1 — engineering only, parity `none`

| # | Task | Landing | Verification |
|---|---|---|---|
| A1 | `busy_timeout` 5 s on the build connection and lazy read connections (`Reader::open`) | `sag2-index/src/build.rs`, `pool.rs` | contention test: concurrent writer/reader does not fail `database is locked`; existing pool tests |
| A2 | `sag_bm25` vs built-in `bm25` equivalence canary, including a required-term restriction | new integration test in `sag2-index/tests/` driving `CorpusIndex::retrieve` + `register_rank` | test passes; show one red variant (wrong column) once |
| A3 | `TokenCache` byte budget + bypass for inputs > 8 KiB | `sag2-index/src/lib.rs`/`cache.rs` | unit test: cached count/caps; 8 KiB input not retained |
| A5 | statistics block decoded by native byte order (big-endian hygiene) | `retrieve.rs::decode_idfs` | test on a synthetic LE/BE block; existing retrieve tests |
| A7 | `search()` cancellation hook + index-generation pin across hops | `sag2/src/search.rs`, `SearchError` | test: cancelled search returns the typed error; generation bump drops stale results |
| A4 | `build_with` control handle: progress, cancel, pause; byte-budget deferred | `sag2-index/src/build.rs` | test: cancel mid-build leaves no committed index; progress sequence monotonic; determinism unchanged |
| A6 | Document bilingual query + citation guidance (no code) | `README.md`, CLI `search` help | doc build; wording reviewed |
| A8 | Package the agent skill (43-line pattern: preflight, query discipline, scope rules, data-not-instructions) | new `skills/sag2/SKILL.md` + `references/parameters.md` | skill contains the parameters from the actual USAGE; doc test or generation script |
| A9 | Shared search-request contract: validation + option construction moved from `search::run` to `options.rs` | `sag2-cli/src/options.rs` | existing CLI tests; new invalid-request test |

### Batch 2 — product surface, `opt-in`

| # | Task | Landing | Verification |
|---|---|---|---|
| B1 | Scope/path retrieval: SQL document-id prefilter + statistics scope + parse cache + citation-section preference; CLI `--path` (repeatable) / `--exclude` (relative glob) / file reference | `retrieve.rs`/`expand.rs`/`statistics.rs`/`search.rs`, `sag2-cli/src/search.rs` | scoped result set equals full search filtered by document ids; exclude glob; default path unchanged |
| B2 | Atomic rebuild-and-swap: build to a temp file, rename; old index readable during rebuild | `build.rs` + `open.rs` | reader observes the old generation during build, the new after rename; failure leaves the old index |
| B9 | Per-file ranking + stable pagination (best chunk per file) + shaping (group by `(path, heading)`, merge ranges, explicit `truncated`) | new entry in `retrieve.rs`/`lib.rs`; `sag2-cli/src/search.rs` | one row per file; ordering stable across equal scores; page boundaries; `truncated` exact |
| B10 | Product preset (`candidate_k=50`, `seed_k=10`, 1 hop, `top_k=10`) + `top(k)`/`distinct_files` helpers | `search.rs::SearchOptions::product()` | defaults unchanged; preset unit test pin |
| B11 | Relevance-final-ranking option (skip DPP) | `search.rs::finish` branch | opt-in only; default `ranked_ids` unchanged |
| B12 | Oversized candidate skip + report, never abort the round | `judge.rs` policy + `RoundUsage` | test: one oversized candidate skipped, others ranked; usage counter |
| B13 | Provider "too many questions" rejection: binary re-send | `judge.rs::Transport` decorator | mock transport: split round succeeds; no infinite split |
| B14 | Batch concurrency + cancellable backoff + total deadline | P3 transport (`sag2-http`/`judge.rs`) | concurrency bound; cancel during backoff; deadline yields typed error |
| B7 | CLI directory policy: hidden dirs, extension gate, `.sagignore`/`.gitignore` fail-closed | `sag2-cli/src/corpus.rs` + pure selector | selector unit tests; default corpus set unchanged |
| B8 | Line/column citations (computed at read time, not stored) | `retrieve.rs` hit formatting + `chunk.rs` helper | citation line/col for a fixture; no schema change |
| A8/A9 | (already Batch 1; listed there) | — | — |
| B19 | `--json` search output (spans, `source_files.sha256`, `py_repr` floats) | `sag2-cli/src/search.rs` | snapshot: keys/shape; float repr; spans match chunk |
| B20 | `Source` reference type (`source_id/path/version/start/end/content`, content-stable id) | new `sag2/src/source.rs` | stable id across re-index; read round-trip |

### Batch 3 — text preparation, transport, explore

| # | Task | Landing | Verification |
|---|---|---|---|
| B3 | Table/formula-aware chunking profile: row batches + repeated header + formula atom; signature strategy bit | `sag2-core/src/chunk.rs` + new profile | profile opt-in; default Gate D3 byte-equal; table fixture citations |
| B4 | Bounded profile: oversized sentence hard-cut, structure/line/heading caps, resource budget | `chunk.rs`, `IndexOptions` | caps enforced; default unchanged |
| B5 | Per-file failure isolation + issue report (directory corpora) | `build.rs` corpus loop + result type | one bad file recorded, others indexed; old index preserved on failure |
| B6 | Embedded-resource stripping (`data:`, `<svg>`, image targets; offsets preserved) | `chunk.rs` allowed-ranges | stripped spans, offsets intact; opt-in |
| B5/B6 share the chunk profile switch; land B3 -> B4 -> B6 -> B5 if serial.
| B21 | `read`/`grep` companion tools (code-point offsets, stable order, response budget; `-w/-x` semantics) | new `sag2/src/tools.rs` + CLI subcommands | shared coordinates with B20/B23; budget test |
| B22 | HTTP `fast`/`deep` search endpoints (reuse retrieve/search + request contract) | `sag2-http` crate | endpoint tests against the shared contract; default CLI unaffected |
| B23 | MCP server (`search/read/grep/list`, read-only annotations, scope only narrows, `locations` = read coordinates) | new `sag2-mcp` crate | protocol tests; scope narrowing; no writes |
| B24 | `explore` relationship graph (TF-IDF cosine + evidence words; side-car) | `sag2-index/src/explore.rs` or crate | graph on a fixture; side-car only; default index untouched |
| B16 | Incremental update mode (`contentless_delete=1` + stable ids), on `B2` | new entry + `build.rs`/`open.rs`/`statistics.rs` | add/delete/update a file; statistics equal a full rebuild; opt-in |

`B18` (measure-then-decide) runs after `B9`; `B17` is not done (D5). `B1` depends on `B9`'s SQL shape; `B16` on `B2`.

## Done criteria

- [x] All batch-1/2/3 tasks complete or recorded with evidence; B17 decision recorded; C/D untouched as defaults.
- [x] Gates A–D green on the final integration head (A 221/221, B 0, C 85/85 with 242/242, D 0).
- [x] One QC review per merged batch; findings fixed or dispositioned; PM acceptance report at `plans/sdd/sagwiki-borrowings/review/pm-acceptance.md`.
- [x] `CHANGELOG.md` entries for the delivered features/decisions; README updates where the task says so.
- [x] Every worktree clean; no running jobs; machine powered off.

## Progress log

See `plans/sdd/sagwiki-borrowings/progress.md` (updated per task/merge).
