# PM Acceptance — SAG-Wiki V10 borrowings (A + B)

**Plan:** `plans/2026-12-03-sagwiki-borrowings.md`
**Source:** `reviews/2026-12-03-sagwiki-vs-sag2rs/README.md` (register A/B, slices 1–7)
**Base:** `fix/audit-2026-11-24` @ `680eece` (the delivered 2026-11-24 audit, superset of `main` @ `92bfdcd`)
**Integration head:** `c4fe8e5` (`feat/sagwiki-borrowings`; code head `3108cab`; docs after)
**Delivery:** local only, not pushed (D2). 98 commits including merges.
**Decision:** **Pass with recorded residuals** — no open Critical/Warning; two register items are recorded decisions (B17, B18), the rest are known limitations below.

## Coverage

| Register | Delivered | Primary commits |
|---|---|---|
| A1 busy_timeout | build + reader connections, contention tests | `1320936` |
| A2 bm25 canary | `sag_bm25` = built-in `bm25`, required-term/excluded ids | `e0f07bf` |
| A3 TokenCache | 8 MiB budget, 8 KiB bypass | `4624352` |
| A4 build control | `build_with`: progress/pause/cancel, rollback | `9e26983` |
| A5 native-endian | stats decode + write-side doc | `de6c36b` |
| A6 docs | bilingual query + citation guidance | `5bb2d75` |
| A7 cancellation/pin | `CancelToken`, `SearchError::Cancelled`, generation pin | `a34eca7` |
| A8 agent skill | `skills/sag2/{SKILL.md,parameters.md}` + drift test | `b55be3d` |
| A9 request contract | shared `SearchRequest` in `options.rs` | `e6d240a` |
| B1 scope/path | resolved document-id scopes, SQL prefilter, CLI `--path/--exclude` | `800a38c` |
| B2 swap | `build_swap`/`open_swap`, CLI `--swap`, old-inode contract | `e45e1fe` |
| B3 tables/formulas | `ChunkProfile` tables/formulas, CLI `--chunk-profile` | `4ff5a74`, `ffd13fa` |
| B4 bounded | hard-cut + caps | `68b05af` |
| B5 per-file isolation | `build_tolerant`, `--skip-invalid`, typed issues | `8a3f23c` |
| B6 embedded resources | `data:`/`<svg>`/image exclusion with offsets | `a07c146` |
| B7 directory policy | `walk::select`, `--walk-policy`, fail-closed ignore | `0047b8c` |
| B8 line/column | `line_column`, `--with-line-columns`, JSON fields | `3c4dab6` |
| B9 per-file pagination | `search_files_page`, `SearchPagination` | `9180c59` |
| B10 product preset | `SearchOptions::product()`, `top`/`distinct_files` | `de5eecb` |
| B11 relevance ranking | `FinalRanking::{Dpp,Relevance}` | `9b93d4b` |
| B12 oversize skip | `Oversized::Skip`, `RoundUsage::skipped_ids` | `0dc70ba` |
| B13 bisect | `BisectTransport` question-count split | `60b9df6` |
| B14 transport controls | `with_concurrency`, `with_deadline`, retry total 600 s | `4f63152` |
| B15 CLI cap | 2000 code points; empty query unchanged | `f5a3490` |
| B16 incremental | `contentless_delete=1`, stable ids, `update` | `68fc6c8` |
| B17 watcher | **not implemented** — recorded decision (no service requirement; source report §建议落地顺序 item 4, plan D5) | — |
| B18 cache hits | **measured, not adopted** — p50 win 88–94 % but 51/257/514 MiB at 2048 entries vs 0.03–0.16 ms; evidence in `progress.md` | — |
| B19 `--json` | py_repr floats, spans, sha256, null source fields | `7d4c7ae` |
| B20 `Source` | content-stable id, verified read | `c8ddc6d` |
| B21 read/grep/list | code-point tools + CLI subcommands | `13d187f`, `07627ce` |
| B22 HTTP API | `sag2-server` fast/deep/status/folders | `4ab9eaf` |
| B23 MCP | JSON-RPC stdio, four read-only tools | `91c12fc` |
| B24 explore | side-car graph, TF-IDF cosine | `d13d8cd` |

C1–C5 are not used on the default path; D items remain research.

## Certification evidence (final head)

- Gate A: 221 cases, 221 passed, 0 failed, 0 ulp flips.
- Gate B: 0 failures (4821 terms, 200000 pairs, 1112064 code points).
- Gate C: 85/85 cases; C-1 242/242 payload bytes and 242/242 digests; C-2 85/85 (run on `3108cab`).
- Gate D: 0 failures (8830 tokenizer segments, 311852 ASCII runs, 6 Unicode tables).
- Default `Sag2ZhV1` + `Lexical` bytes, schema and metadata key set unchanged; the opt-in features are off by default.

## Suites (observed; PM re-ran the load-bearing ones)

`sag2-index` lib 107/107; `incremental` 8/8; `explore` 7/7; `build_swap` 7/7; `sag2-core` chunk 25/25;
`sag2-cli` `build_search` 29/29, bin 43/43; `sag2-server` 10/10; `sag2-mcp` 9/9; `sag2` `tools` 9/9,
`judge_policies` 13/13, `search_oracle` 16/16; `sag2-http` retry 16/16, cancel 14/14, concurrent 1/1.

## QC history

- `qc.md` (batch 1): Request Changes (2 W) -> fixed -> targeted re-review **Approve**.
- `qc2.md` (wave 2a): **Approve**, 3 suggestions -> fixed.
- `qc3.md` (batch 2): **Approve**, 5 suggestions -> fixed.
- `qc4.md` (batch 3): Request Changes (W-001) + 3 suggestions -> fixed (rebuild of non-deletable
  contentless index, stored chunk profile, flag conflict, server docs); suites green.
- `qc5.md` (B14): **Approve**, 3 suggestions -> fixed (dispatch stop, missing tests, doc precision).
No open Critical/Warning.

## Residuals / known limitations (recorded, not blockers)

1. **B17** not implemented (no confirmed watcher service requirement); **B18** measured and not adopted
   (memory-bound, numbers above).
2. Materialised indexes have no path map: scope/read/grep/MCP and `--path/--exclude` refuse them;
   JSON/Source fields are `null`/`SourceMissing`. CLI `build --source-dir` creates a contentless index.
3. A JSONL corpus that stores verbatim absolute `source_files.path` resolves scopes but materialisation
   still refuses it (`SourcePath`) — pre-existing; B1 fixed the silent zero, not the stored-path shape.
4. `sag2-server` has no auth/TLS and assumes loopback; the binary is fast-only (`deep` = 409, library
   `with_judge` required).
5. `--swap` rename-over-open is POSIX-only; on Windows it fails cleanly with the old index intact.
6. Incremental mode: FTS5 `%_data` averages repair is tied to the bundled SQLite 3.50.2 and validated by
   `integrity-check`; tombstones accumulate until natural merges; `--walk-policy`/`--skip-invalid` indexes
   are not updatable; ids after an update differ from a fresh build's sequential ids (compare by
   path/span/score).
7. `--incremental` upgrades an older non-deletable contentless index with a one-time rebuild; the mode is
   not encoded in the signature (the inspected DDL decides).
8. A5's round-trip test is order-agnostic on little-endian hosts; the native-order contract is documented
   at the writer (`sag2-rank-sys`).

## Delivery

2026-12-03: accepted on `feat/sagwiki-borrowings` — 99 commits on top of the audit delivery
`680eece`, local only.
2026-12-04: fast-forwarded into `main` at the user's request; `main` also carries the 141-commit
2026-11-24 audit delivery (`680eece`) the branch was built on. Not pushed. All 32 local branches
are contained in the merged head; feature branches and worktrees are left in place.
