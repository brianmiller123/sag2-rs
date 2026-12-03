---
report_kind: qc
reviewer: qc-specialist
reviewer_index: 4
plan_id: "sagwiki-borrowings"
verdict: "Request Changes"
generated_at: "2026-12-03"
---

# Code Review Report

## Reviewer Metadata
- Reviewer: @qc-specialist (single-seat Batch 3 final review; assigned focus `architecture_maintainability`)
- Runtime Agent ID: Batch3Qc
- Runtime Model: deepseek/deepseek-flash
- Review Perspective: architecture coherence and maintainability risk; opt-in/default separation, schema and flag gating, transport contracts, side-car scope, merge integrity
- Report Timestamp: 2026-12-03T23:55:00+08:00

## Scope
- Changed scope: Batch 3 of `sagwiki-borrowings` — B3/B4/B6 `4ff5a74`/`68b05af`/`a07c146` (merged `9549db8`), B5 `8a3f23c` (merged `eaa5ccb`), B24 `d13d8cd` (merged `abad114`), B21 `13d187f` + B23 `91c12fc` (merged `4b92349`), B3 compile fix `991efcf`, B22 `4ab9eaf`/`9932c39` (merged `56cc906`), build flags `ffd13fa`/`07627ce` (merged `c680a93`), B16 `68fc6c8` (merged `138f058`), and the batch-2 QC fixes `6531d4e` inside the range.
- Reused evidence: PM-verified suites recorded in `progress.md` (`build_search` 25/25, CLI bin 43/43, `sag2-server` 10/10, `tools` 9/9, `explore` 7/7, `chunk` 25/25, `search_oracle` 16/16); not re-run by this seat.
- plan_id: `sagwiki-borrowings`
- Review range / Diff basis: `d77d566..138f058`
- Working branch (verified): `feat/sagwiki-borrowings` @ `138f058`
- Review cwd (verified): `/home/pop/AI/code/sag2/sag2-rs.worktrees/fix-audit-integrate`
- Files reviewed: 34 changed files across the focus list (61 changed in range; doc/test-literal hunks sampled)
- Truncated coverage: budget stop — not deeply reviewed: `explore` scoring internals beyond `graph` (`vectors`/`summarize` math), the full `crates/sag2-server/tests/api.rs`, `crates/sag2-http/tests/cancel.rs`, bench/skill/CN-only doc hunks, and `CHANGELOG.md` (owned by a concurrent writing seat). The verdict stands for the reviewed scope.
- Analysis methods: `git diff`/`git show`/`git log`, read, grep, dual-path comparison (default vs opt-in, materialised vs contentless, request vs library retrieval); no test/build/lint/install run.
- Runtime evidence note: the B16 `crates/sag2-index/tests/incremental.rs` suite (8 tests, incl. SQLite `integrity-check`) and the CLI `build_incremental_then_update_round_trips` are added but not recorded as run in the ledger — `Needs L4/PM Acceptance verification` for the FTS averages repair and the update round trip.

## Check Disposition
| # | Focus question | Answer from source |
|---|---|---|
| 1 | B16 schema/flag gating and default bytes | `IndexOptions::incremental` is refused without `source_dir` (`open/options.rs:145-148`, `build.rs:609-611`); only the contentless FTS DDL changes and only when set (`build.rs:684-699`); the flag is absent from `metadata.signature` and from `build_inner`'s default path. A default build's DDL/signature/bytes are unchanged (`default_profile_keeps_the_pre_change_fixture`, CLI `a_default_build_keeps_the_certified_signature_and_bytes`). Flag *upgrade* gating fails: see W-001. |
| 2 | B16 signature rule | `signature_with` appends `+tables/+formulas/+bounded/+resources` inside the existing `chunk_policy` field; default bytes are `signature()`'s (`signature.rs` test). `changed_analysis_field` skips field 0 so an update may move the fingerprint while still refusing a chunk-target/schema/policy mismatch, and `field_value` names the stored/requested value. Pass. |
| 3 | B16 update transaction and rollback | Walk/decode/empty checks precede the write transaction; deletes are FTS-by-`chunks.id` → `chunks` → `source_files`, then re-chunks under the same `document_id`, new ids above the maxima, duplicate rule applied. A failed decode leaves bytes identical and a trigger-aborted write rolls back all tables (tests `a_failed_update_*`, `a_write_failure_rolls_back_every_statement`). Pass. |
| 4 | B16 FTS `%_data` averages repair | `'flush'` saves stale totals and clears `bTotalsValid` (verified in bundled SQLite 3.50.2 `sqlite3Fts5StorageSync`), then rowid 1 (`FTS5_AVERAGES_ROWID`) is rebuilt from `%_docsize` with SQLite's exact varint encode/decode; commit-time `xSync` therefore cannot overwrite it. Tests compare `avgdl`/statistics with a full rebuild and run SQLite's `integrity-check`. Mechanism sound; runtime run pending (see Scope note). |
| 5 | B16 statistics/integrity parity | Update's keeper set, title phrasing, alias map, `diversity_tokens` frequencies, `total = COUNT(*)` and `document_count = COUNT(DISTINCT document_id)` match the contentless build's definitions (`build.rs:828-960` vs `1399-1660`); `source_statistics_complete` stays true; `rust_index_metadata` is recreated with the same keys. Pass. |
| 6 | B22 request parsing, thread cap, limits | `POST /v1/search` only; unknown fields, non-string/empty `paths`/`exclude`, missing/empty/oversized query (>2000 cp), unknown mode, `limit` outside `1..=100` → 400; head 16 KiB → 431, body >64 KiB → 413, `transfer-encoding` refused; 64-connection cap → 503; read/write 10 s timeouts; one read-only `CorpusIndex`. Pass. |
| 7 | B22 fast/deep parity, 409, scope, no writes | `fast` calls `retrieve_scoped` (same `sag2_bm25`), `deep` calls `sag2::search` with `candidate_k = limit+1`; tests compare both against the library. `deep` without a judge → 409 `decision_not_configured` before work. Scope uses `resolve_scope`; materialised `paths`/`exclude` → 400; a nonexistent scope yields 0 rows. Index opened with `READ_ONLY`; no handler writes. Pass. |
| 8 | B21/B23 coordinates, budget, index-only set, JSON-RPC | Tools share code-point offsets with `Source`/`read` (grep `offset/length` feed `read`); read caps 10 000 cp, grep 2 000 cp of match+context with `has_more`/`truncated`; the file set is `source_files` only (`source_files_matching`, `SOURCE_FILE_ROWS_SQL ORDER BY path`) and every body goes through the sha256-confined read. MCP methods/params are validated, failures are `isError` results, only protocol faults are JSON-RPC errors; all four tools carry `readOnlyHint` and the crate has no write path. Pass. |
| 9 | B24 side-car, no schema, regression intents | `<index>.explore.json` holds `{version, analysis, documents}` keyed by fingerprint; `store` writes a temp file then renames (best-effort, cache-only); the test compares `sqlite_master` + `rust_index_metadata` before/after and there is no `explore` table. Cached terms exclude copyright/footer and import lines; the shared-import regression intent is pinned. Pass. |
| 10 | B5 failure isolation and fail-fast default | `load_skipping`/`build_tolerant*` are opt-in; skipped inputs are reported sorted and recorded as `!unreadable`/`!not-utf8` in the fingerprint (distinct from a hex digest), so repair/removal moves the signature; the default `load_with`/`build` still fails on the first bad input; CLI refuses `--skip-invalid` for a JSONL input and forbids it with `--incremental`. Pass. |
| 11 | B3/B4/B6 default span parity, resource offsets, signature bits | All opt-in paths are behind `profile.contains(..)`; the default block walk is the previous one (`specials` empty) and the pre-change fixture is pinned byte-for-byte under both `chunk_document` and `chunk_document_with(DEFAULT)`. Resource exclusion builds absolute allowed segments, never deletes text, and keeps table/formula offsets into the unfiltered document; table batches repeat the header and cite exact rows; bounded caps (line/structure/heading/64 Ki unit/64 MiB bytes) fail with typed `ResourceLimit`. Pass. |
| 12 | Build flags: default unchanged, precedence in merged `build.rs` | Default `--chunk-profile`/`--source-dir`/`--incremental` are off; `parse_chunk_profile` rejects unknown tokens before creating the output; `--source-dir` must be a directory; `--incremental` implies `source_dir = input` and refuses JSONL/`--walk-policy`/`--skip-invalid`. Precedence is deliberate but silently overrides an explicit `--source-dir` (S-002). |
| 13 | Merge resolutions | `c680a93` adds both flags without losing `--swap`/`--skip-invalid`/`--walk-policy`; `56cc906` adapts `Server::folders` to the `SourceFile` accessor kept from the tools side and leaves one public `CorpusIndex::source_files`; `138f058` resolves `build.rs` (source-dir/incremental block), `build_search.rs` (pure additions, both flag and B16 tests) and `README.md` (all three sections present). No duplicated helper or lost parent hunk found. |

## Findings

### 🔴 Critical
_None._

### 🟡 Warning
- **W-001** `sag2-cli build --incremental` cannot enable the incremental schema on an existing contentless index: with an equal corpus fingerprint the §3.4 table returns `Reuse`, so the old `chunk_fts` (no `contentless_delete=1`) is kept, yet the CLI prints `incremental: true`, and `update` then refuses with the advice to "build it with the incremental option" — which re-reuses the same artifact. `IndexOptions::incremental` documents "a reuse decision never upgrades an existing default artifact" and "rebuilding … replaces its chunk_fts table", but no CLI/`RebuildPolicy` path forces that rebuild (`--force` only accepts foreign files; `Built`/`Reused` is decided before it). Fix: in `open_impl`, when `options.incremental` and the existing `chunk_fts` DDL lacks `contentless_delete=1`, force `Decision::Rebuild` (new additive `RebuildReason`), or make the CLI refuse the no-op with an actionable remedy (delete/rebuild) instead of printing `incremental: true`.
  - Verification: dual-path comparison + read/grep anchor — `crates/sag2-index/src/open/decide.rs:214-230` (signature equal → `Reuse`), `crates/sag2-index/src/open.rs:440-465` (no incremental gate), `crates/sag2-cli/src/build.rs:268-285` (`RebuildPolicy::OnCorpusChange`), `crates/sag2-cli/src/build.rs:295` (`incremental: true`), `crates/sag2-index/src/open/options.rs:95-110` (doc), `crates/sag2-index/src/build.rs:222-230` (error text), `README.md:539-546`.
  - Expected vs observed: expected an existing contentless artifact to become updatable (or the CLI to report that it did not), because the update error names `build --incremental` as the repair; observed `action: Reused` with the non-deletable FTS schema, a false `incremental: true`, and an `update` refusal whose remedy loops.

### 🟢 Suggestion
- **S-001** `sag2-cli update` hardcodes `chunk_profile: ChunkProfile::DEFAULT`, so an index built with `build --incremental --chunk-profile tables` (an allowed combination) can never be updated: the provenance preflight correctly refuses with `SignatureMismatch { field: "chunk_policy" }`, but the CLI offers no `--chunk-profile` to pass the stored value. Add the flag (parsed like `build`'s) or record the profile and default to it; otherwise the error names a parameter the caller cannot supply.
  - Verification: read/grep anchor — `crates/sag2-cli/src/update.rs:143-156`; `crates/sag2-index/src/build.rs:1490-1510`; `crates/sag2-cli/src/build.rs:180-195`.
  - Expected vs observed: expected every opt-in layout combination to be maintainable or refused with a usable remedy; observed a typed refusal with no CLI input that satisfies it.

- **S-002** `--incremental` silently overrides an explicit `--source-dir` (`source_dir: if incremental { Some(input) } else { source_dir }`), while the `--source-dir` usage text still says each corpus row is read from that directory. Refuse the combination or document the precedence (the signature then records `--input`, not `--source-dir`).
  - Verification: read anchor — `crates/sag2-cli/src/build.rs:268-277`, USAGE text `:24-61`, `README.md:527-546`.
  - Expected vs observed: expected a caller-supplied tree to be honored or the conflict rejected; observed it is accepted and ignored with no warning.

- **S-003** The `sag2-server` binary exposes no way to install a judge (only the library's `with_judge` does), so every `deep` request from the shipped binary is 409 `decision_not_configured`; it starts with "fast only; deep needs a configured judge". Document the binary as fast-only or add a judge/transport flag so the advertised `deep` mode is reachable without an embedder.
  - Verification: read anchor — `crates/sag2-server/src/main.rs:53-77`; `crates/sag2-server/src/lib.rs:275-292` (`with_judge`); `crates/sag2-server/tests/api.rs:300-316` (409 test).
  - Expected vs observed: expected the delivered binary to serve or explicitly scope both documented modes; observed `deep` is unreachable from the binary though the contract and README list it.

- **S-004** The progress ledger is stale at the reviewed HEAD: it still says "B16 (incremental) still in flight" and never records the `68fc6c8`/`138f058` merge, its files or the added `incremental` suite. The plan's success criterion 1 requires each item's evidence in the ledger; the PM's final documentation pass should append the B16 result (commit, tests, the W-001 limitation).
  - Verification: read anchor — `plans/sdd/sagwiki-borrowings/progress.md:121-134` vs `git log --oneline -1` (`138f058`).
  - Expected vs observed: expected the ledger to reach B16 at its merge; observed the last plan commit (`1549333`) predates B16 and the file still marks it in flight.

## Source Trace
- Finding ID: W-001 — Source Type: git-diff|read|grep — Source Reference: `crates/sag2-index/src/open/decide.rs:214-230`; `crates/sag2-index/src/open.rs:440-465`; `crates/sag2-cli/src/build.rs:268-295`; `crates/sag2-index/src/open/options.rs:95-110`. Confidence: High.
- Finding ID: S-001 — Source Type: read|grep — Source Reference: `crates/sag2-cli/src/update.rs:143-156`; `crates/sag2-index/src/build.rs:1490-1510`. Confidence: High.
- Finding ID: S-002 — Source Type: read — Source Reference: `crates/sag2-cli/src/build.rs:268-277`, `:24-61`; `README.md:527-546`. Confidence: High.
- Finding ID: S-003 — Source Type: read — Source Reference: `crates/sag2-server/src/main.rs:53-77`; `crates/sag2-server/src/lib.rs:275-292`. Confidence: High.
- Finding ID: S-004 — Source Type: read — Source Reference: `plans/sdd/sagwiki-borrowings/progress.md:121-134`. Confidence: High.

## Summary
| Severity | Count |
|----------|-------|
| 🔴 Critical | 0 |
| 🟡 Warning | 1 |
| 🟢 Suggestion | 4 |
| ⚪ Unconfirmed | 0 |

Runtime evidence pending (L4/PM): `cargo test -p sag2-index --test incremental` and the CLI `build_incremental_then_update_round_trips`, which pin the FTS averages repair and the update round trip.

**Verdict**: Request Changes
