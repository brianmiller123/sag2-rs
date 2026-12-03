---
report_kind: qc
reviewer: qc-specialist
reviewer_index: 3
plan_id: "sagwiki-borrowings"
verdict: "Approve"
generated_at: "2026-12-03"
---

# Code Review Report

## Reviewer Metadata
- Reviewer: @qc-specialist (single-seat wave 2b/2c review; `qc-specialist-3` slot/focus as dispatched)
- Runtime Agent ID: qc-specialist (Batch2Qc)
- Runtime Model: deepseek/deepseek-flash
- Review Perspective: architecture coherence and maintainability risk; default-vs-opt-in separation, contract shape, fail-closed policy and merge integrity
- Report Timestamp: 2026-12-03T23:20:00+08:00

## Scope
- Changed scope: wave 2b/2c of `sagwiki-borrowings` — B12 `0dc70ba`, B13 `60b9df6` (judge policies), B7 `0047b8c` (`walk::select`, `build --walk-policy`), B20 `c8ddc6d` (`Source`, `source_document`/`source_identity`), B8 `3c4dab6` (`line_column`, `Hit::line_column`/`document_text`, `--with-line-columns`), B10 `de5eecb`, B11 `9b93d4b`, B15 `f5a3490`, B19 `7d4c7ae`, the scope fixes `42e6787`/`55b59fd`/`bff23c3`, and merge resolutions `0df5c0b`/`6cdf01b`/`dc4e82b`/`d2efd99`/`d77d566`.
- Reused evidence: PM-verified `judge_policies` 7/7, `walk` 8/8, `source` 6/6, `chunk` 12/12, CLI `build_search` 19/19, CLI bin 32/32, `search_oracle` 15/15 (not re-run by this seat).
- plan_id: `sagwiki-borrowings`
- Review range / Diff basis: `697e069..d77d566` (commit list as assigned)
- Working branch (verified): `feat/sagwiki-borrowings` @ `d77d566` (`git branch --show-current`)
- Review cwd (verified): `/home/pop/AI/code/sag2/sag2-rs.worktrees/fix-audit-integrate` (`git rev-parse --show-toplevel`)
- Files reviewed: 27 changed files (all diff hunks) plus directly affected context (`open.rs` build/open source-dir resolution, `build.rs` `full_doc`/contentless text, `search.rs` `finish`/`accumulate`, `signature.rs` resolution).
- Commit range: `697e069..d77d566` (some intermediate merge commits are ancestors, hence not all listed as first-parent entries)
- Analysis methods: `git diff`/`git show`, read, grep, dual-path comparison (default vs opt-in, text vs JSON, materialised vs contentless); no test/build/lint/install run.

## Check Disposition
| # | Question (abridged) | Answer from source |
|---|---|---|
| 1 | B12/B13 default vs opt-in; Gate C JSON | `BatchedJudge.oversized` defaults to `Oversized::Error` (`judge.rs:673`); `RoundUsage.skipped_ids` is empty by default and `RoundUsage`/`BatchDetail` are never serialized by `gate_c.rs`/`search_dump.rs`, which build `Usage` JSON field-by-field (`gate_c.rs:326-352`, `search_dump.rs:948-965`). Gate C sets `final_ranking: Dpp` explicitly. `BisectTransport` is a standalone decorator, not wired into any default/replay transport. Pass. |
| 2 | B7 fail-closed rules; default walker unchanged | `WalkError::Rule` on unreadable/malformed rule files and on `symlink_metadata` errors, `WalkError::NotUtf8` rather than a drop; hidden dirs skipped before descent; extension allow-list case-insensitive/exact; `.gitignore`/`.sagignore` layered root-down without `.git`. Default `Corpus::load` → `load_with(input, None)` → untouched `collect_files`; `--walk-policy` is opt-in and refused for a JSONL file. Pass. |
| 3 | B20 source read + id stability | `CorpusIndex::source_document` → `Session::source_document` → `read_document_source`, the same `source_files` row + `confined_to_tree` + `read_source` + sha256 + UTF-8 path the materialiser uses (single read path). Id = SHA-256 of `path NUL version NUL start NUL end`, raw (unclamped, unmerged) code points, documented; tests cover same-passage/rebuild stability and version change. `SourceError::Read` passes `QueryError` through unchanged. Pass. |
| 4 | B8 default text and opt-in field | Without the flag `citation` is `""`, so both hit lines keep their exact previous bytes (`retrieve` plain 4 fields, judged 5 fields). With it, a fifth field `line:column` is appended on plain and judged paths. `line_column` is 1-based on both axes, counts code points, CRLF resets at `\n`, past-end clamps. Materialised reads use `Hit::document_text` = `full_doc.strip_prefix(title + "\n")`, matching `build.rs`'s `full_doc = "{title}\n{text}"`. Pass. |
| 5 | B10/B11 defaults | `SearchOptions::product()` sets `candidate_k=50`, `max_hops=1` and inherits `seed_k=10`/`expansion_term_limit=20` (Default constants verified `100/10/2/20`); `Default` untouched. `finish` `Dpp` branch is byte-for-byte the previous algorithm; `Relevance` is `ordered[..min(len, candidate_k)]`, no `rank_dpp`. Pass. |
| 6 | B15 cap boundary | `> 2000` code points refused in `SearchRequest::parse` before `open_recorded`; exactly 2000 accepted; library `search()` uncapped (test). Empty query deliberately stays legal to keep P's pinned zero-hit behaviour; documented on `MAX_QUERY_CHARS` and in the ledger. Pass (documented deviation from the design's "refuse empty"). |
| 7 | B19 JSON shape/floats/nulls | `json_hit` emits exactly `document_id,title,score,jev_score,fusion_score,path,start_char,end_char,sha256`; jev/fusion null without judge; path/sha256 null on a materialised index (`source_identity` → `Ok(None)`); `start_char/end_char` from first/last span; floats via `Value::Float` (`1e-07`, `-1.5` pinned). `--json` suppresses the text header and prints one compact object. Design-note gap → S-001; pre-existing materialised/index-read caveat below. |
| 8 | Merge resolutions (`options.rs`/`search.rs`/`build_search.rs`) | Both `json` and `with_line_columns` are parsed and copied into `SearchRequest`; `run` suppresses headers in JSON mode and dispatches; `retrieve`/`search_with_oracle` each implement JSON and text branches; `with_line_columns` is read in both text paths (not dead); `search_options` keeps `Default` (Dpp). The `build_search.rs` resolution restores the missing brace and keeps both flag tests. No lost parent-side change; both features reachable. |
| 9 | `BASE_SQL`/`PRUNE_NEEDLE` + default bytes | Neither constant's value changed; scoped/pruned statements are still derived by substituting one occurrence, now guarded by `replace_once` (panics on absent/repeated anchor) with slot constants matching bind order (base 4/5, pruned 5/6, files-total 3, files-page 4). Default text output, default `SearchOptions`, default walker and default chunking are unchanged. Pass. |
| 10 | B12/B13 edge behaviour | `Skip` omits the candidate, scores the rest, reports `skipped_ids` in input order and counts only scored judgments; default still returns the contract error with no request sent. Bisect splits `n/2 |n-n/2`, preserves model/state, merges answers in order, counts every rejected send, and returns the provider error at `n=1`. Two observations → S-002/S-003. |

## Findings

### 🔴 Critical
_None._

### 🟡 Warning
_None._

### 🟢 Suggestion
- **S-001** `--json` omits the derived `line:column` fields that `batch-2-design.md` B19 lists ("plus derived line/col labelled as derived"), and `--with-line-columns` is silently a no-op under `--json` (the JSON branch never reads it). The pinned key set is exactly nine fields and `start_char/end_char` are present, so no citation data is lost (a consumer can derive positions); the top-level plan (`plans/2026-12-03-sagwiki-borrowings.md:101`) names only spans + `sha256` + `py_repr`, and S7-3 makes line numbers conditional, so this may be a deliberate narrowing — but it is not recorded as a decision. Fix: either add derived `line`/`column` (labelled derived) to the JSON hit, or record the omission in the design/progress and state that `--with-line-columns` does not affect `--json`.
  - Verification: diff/read anchor — `crates/sag2-cli/src/search.rs:144-216` (`json_hit`/`json_report`, no citation call); `crates/sag2-cli/tests/build_search.rs:944-1000` (exact 9-key set); `plans/sdd/sagwiki-borrowings/batch-2-design.md:83-86`; `plans/2026-12-03-sagwiki-borrowings.md:101`; `reviews/2026-12-03-sagwiki-vs-sag2rs/slice-7-surfaces-agent.md:192-198`.
  - Expected vs observed: design note expects derived line/col labelled as derived; observed JSON has spans only and the flag is ignored in JSON mode.

- **S-002** Under `Oversized::Skip`, `RoundUsage.skipped_ids` is recorded and the direct `BatchedJudge::score` caller sees it, but `search()`'s `accumulate` copies only requests/judgments/tokens/batches into `Usage`, and `JudgeTrace` carries only `batches`; a product caller of `search()` (the intended consumer) therefore cannot observe an omitted candidate, which is exactly the "silent omission" risk recorded for S5-3. Fix: carry skipped ids on `Usage` and/or `JudgeTrace` (or `SearchResult`), keeping the default empty so Gate C JSON stays unchanged.
  - Verification: read/grep anchor — `crates/sag2/src/judge.rs:599-617`; `crates/sag2/src/search.rs:225-240,768-782`; `crates/sag2-cli/src/verify/gate_c.rs:326-352`.
  - Expected vs observed: skipped ids are surfaced to the caller that must report omissions; observed they are dropped one layer above `BatchedJudge`, so `search()` returns results with no record of what was omitted.

- **S-003** `question_count_rejection` classifies any `FatalReason::Status { 400 | 413 | 422 }` as a question-count rejection without the message-phrase half of W's matcher (the transport discards the body), so an unrelated 400/413/422 on a multi-question batch is bisected all the way to single questions (~`2n-1` requests) before the same error surfaces. The split is bounded (ends at `n=1`), opt-in and documented, and `Contract` details still require a phrase, but the request amplification on a non-question 4xx is avoidable overhead. Fix: when the status carries no body, consider a single depth cap or a phrase check on transport-provided detail before recursing.
  - Verification: diff/read anchor — `crates/sag2/src/judge.rs:461-530`; `crates/sag2/tests/judge_policies.rs:313-344` (only 401 is pinned as non-question).
  - Expected vs observed: design says "HTTP 400/413/422 + message phrases"; observed the status alone triggers a full bisect chain for any of those codes.

- **S-004** The agent-facing `skills/sag2/references/parameters.md` documents `--json` and `--walk-policy` but not `--with-line-columns` (nor the pre-existing `--path`/`--exclude`), and the `--json` row lists only `mode`/`limit`/`hits` while the report also carries `index`/`profile`/`judge` and the per-hit keys. The drift test is one-directional (`parameters.md` ⊆ usage), so a new flag can ship undocumented. Fix: add the missing flag rows and align the `--json` key summary.
  - Verification: read/grep anchor — `skills/sag2/references/parameters.md:20-37`; `crates/sag2-cli/src/options.rs:378-399`; `crates/sag2-cli/src/search.rs:33-47`.
  - Expected vs observed: the packaged skill should advertise the citation surface it now exposes; observed an agent reading only the skill would not discover `--with-line-columns` and would see an incomplete JSON key list.

- **S-005** The contentless branch of `--with-line-columns` (`line_columns` → `CorpusIndex::source_document`) has no CLI-level test: the CLI citation test builds a materialised JSONL index, and `crates/sag2/tests/source.rs` covers the sha256-verified read only at library level. The fallback is a two-line branch, but it is the one that can fail with `SourceChanged`/`SourceIo` at output time. Fix: add a `--source-dir --with-line-columns` CLI case (contentless fixture) asserting the same `line:column` field.
  - Verification: read/grep anchor — `crates/sag2-cli/src/search.rs:102-127,236-276`; `crates/sag2-cli/tests/build_search.rs:820-940` (materialised only); `crates/sag2/tests/source.rs:1-205`.
  - Expected vs observed: changed behaviour has an end-to-end test on both storage layouts; observed only the materialised layout is exercised through the CLI.

## Source Trace
- Finding ID: S-001 — Source Type: git-diff|read — Source Reference: `crates/sag2-cli/src/search.rs:144-216`; `plans/sdd/sagwiki-borrowings/batch-2-design.md:83-86`; `plans/2026-12-03-sagwiki-borrowings.md:101`. Confidence: Medium.
- Finding ID: S-002 — Source Type: read|grep — Source Reference: `crates/sag2/src/search.rs:225-240,768-782`; `crates/sag2/src/judge.rs:599-617`. Confidence: High.
- Finding ID: S-003 — Source Type: git-diff|read — Source Reference: `crates/sag2/src/judge.rs:461-530`. Confidence: Medium.
- Finding ID: S-004 — Source Type: read|grep — Source Reference: `skills/sag2/references/parameters.md:20-37`; `crates/sag2-cli/src/options.rs:378-399`. Confidence: High.
- Finding ID: S-005 — Source Type: read|grep — Source Reference: `crates/sag2-cli/src/search.rs:102-127`; `crates/sag2-cli/tests/build_search.rs:820-940`; `crates/sag2/tests/source.rs:1-205`. Confidence: High.

## Summary
| Severity | Count |
|----------|-------|
| 🔴 Critical | 0 |
| 🟡 Warning | 0 |
| 🟢 Suggestion | 5 |
| ⚪ Unconfirmed | 0 |

**Verdict**: Approve
