---
report_kind: qc
reviewer: qc-specialist
reviewer_index: 5
plan_id: "sagwiki-borrowings"
verdict: "Approve"
generated_at: "2026-12-03"
---

# Code Review Report

## Reviewer Metadata
- Reviewer: @qc-specialist (single-seat focused QC of B14)
- Runtime Agent ID: B14Qc
- Runtime Model: deepseek/deepseek-flash
- Review Perspective: B14 concurrency/deadline/retry-total correctness — order-preserving merge, first-error semantics, `RoundUsage` equality, cancellation fan-out, deadline and retry bounds, default-path invariance; architecture/maintainability secondary
- Report Timestamp: 2026-12-03T23:16:13+08:00

## Scope
- Changed scope: B14 of `sagwiki-borrowings` — the eight files of `4f63152` (`crates/sag2/src/judge.rs`, `crates/sag2-http/src/{transport.rs,config.rs,lib.rs}`, `crates/sag2-bench/src/search_dump.rs`, `crates/sag2/tests/judge_policies.rs`, `crates/sag2-http/tests/{concurrent.rs,retry.rs}`) and the directly affected interfaces (`Judge`/`Transport::canceller`/`end_round`, `search.rs`/`async_index.rs` round threading, `journal.rs` delegation, tokio 1.54.1 current-thread `block_on` as read-only evidence for the concurrent HTTP test).
- Reused evidence: none for B14; this seat read the code and diff only. The new tests' execution is not recorded in the plan ledger — `Needs L4/PM Acceptance verification` for their runtime result (not a review-channel failure; the source channel was intact).
- plan_id: `sagwiki-borrowings`
- Review range / Diff basis: feature commit `4f63152`, merge `1e1359e` (`bdb3c4c..1e1359e`); `git diff 1e1359e 4f63152 -- <the eight B14 files>` is empty, so the merge carries the feature tree unchanged. Worktree HEAD advanced to `8a65529` while reviewing; `git diff 1e1359e 8a65529` is `CHANGELOG.md` only.
- Working branch (verified): `feat/sagwiki-borrowings` @ `8a65529`
- Review cwd (verified): `/home/pop/AI/code/sag2/sag2-rs.worktrees/fix-audit-integrate` (`git rev-parse --show-toplevel`)
- Files reviewed: 8 changed + 4 directly affected source files (`search.rs`, `async_index.rs`, `journal.rs`, `tests/common/mod.rs`)
- Analysis methods: `git show`/`git diff`/`git rev-parse`, read, grep, dual-path comparison (sequential vs concurrent; default vs configured; caller-thread round vs worker round); no test/build/lint run.

## Check Disposition
| # | Focus question | Answer from source |
|---|---|---|
| 1 | Order-preserving merge (Gate C-2) | Results land in `results[index]` per `next.fetch_add` index and are drained in index order (`judge.rs:968,986,993-1001`), so `details`/`answers`/`RoundUsage.batches` keep the sequential batch order. The test compares the whole `RoundUsage` (`judge_policies.rs:462-494`), which fails if batch order is swapped because `candidate_count` differs per batch. Pass. |
| 2 | First-error semantics | Drained in order and the first `Err` returns, so the error is the earliest failing batch in request order — matching the sequential loop's first failure. Later batches still run (S-001). Pass for the returned result. |
| 3 | `RoundUsage` equality | `BatchOutcome.detail` is the old inline `BatchDetail` verbatim; `requests`/tokens sum over the same ordered `details`; `skipped_ids`/`judgments` are computed before the window. Identical to the sequential round. Pass. |
| 4 | `Mutex`/`AtomicUsize` correctness | One `fetch_add` claim per index; queue and result slots under their own `Mutex` with poison recovery; merge after `thread::scope` join (happens-before). `expect("each batch is claimed once")` and `expect("every batch was scored exactly once")` hold: every index is claimed once, every claim stores a result, and a worker panic makes `scope` resume-unwind instead of reaching the merge. Pass. |
| 5 | Thread-scope lifetimes / `Transport: Sync` | `Transport: Send + Sync` (`judge.rs:444`), so `&BatchedJudge<T>` crosses into `scope.spawn`; borrowed `state: &str`, queue and slots outlive the join; `WorkerRound<'_>` is created and dropped on the worker. Pass. |
| 6 | Cancellation fan-out and late registrant | `register` checks `cancelled` under the same `workers` mutex that `cancel` latches under, so a worker either is in the drained list or sees the latch and cancels its own round immediately (`judge.rs:712-736,955-965`). The caller-thread `CONCURRENT_ROUND` is set by `Judge::canceller` and read by `score_owned` on the same thread; `run_round` guarantees that (obtains the handle and runs `search_sync` in one closure). Pass. |
| 7 | Deadline counting packing | `started = Instant::now()` is taken at the top of `score_owned`, before `state()`/packing, and both paths compare against it (`judge.rs:1188,973,1233`). Pass. |
| 8 | In-flight overrun bound | A batch already in flight finishes; workers start no new batch once `elapsed >= limit`. The overrun is therefore one in-flight request per worker, and for `HttpTransport` each attempt is clamped to the remaining retry total (`transport.rs:581`); it is **not** bounded by the round deadline itself (see S-003 for the doc claim). |
| 9 | Retry-total clamps / zero budget | Top-of-loop and post-attempt `saturating_sub` → `Deadline` before an attempt starts; delay clamped to `remaining`; attempt `.timeout(self.timeout.min(remaining))` (`transport.rs:427-433,506-512,577-582`). A zero budget returns `Deadline` before the first attempt (tested, `retry.rs:391-407`). Pass. |
| 10 | 600 s default (HTTP-only) | The default lives on `HttpTransport::new` only (`transport.rs:36,319`); `JudgeConfig` defaults and propagates it (`config.rs:48,73,108-111`). No non-HTTP transport gains a retry loop; replay/journal delegate and Gate C unaffected. Documented in the crate docs and CHANGELOG. Pass. |
| 11 | Default concurrency=1 payload bytes | `score_batch` builds the same `Payload` (`state.to_owned()` replaces the old `state.clone()`, same bytes; question order unchanged) and the same validation/merge; `concurrency: 1` routes to the old loop. Payload-pinning tests (`judge_budget`, Gate C replay) still exercise that path. Pass. |
| 12 | Test quality / barrier can't pass sequentially | The barrier version needs two overlapping requests; with one worker the first `Barrier::wait` blocks forever, so the test cannot pass sequentially — but it hangs rather than failing (S-002). The cancel test's worker-round assertion (`opened == 3`) would fail cleanly if fan-out broke. Pass with the hang caveat. |

## Findings
### 🔴 Critical
_None._

### 🟡 Warning
_None._

### 🟢 Suggestion
- **S-001** A concurrent round does not stop dispatching after a batch has failed: the worker loop stores the error and continues `fetch_add`, so every remaining batch beyond the current window is still sent (and billed/journaled), whereas the sequential loop returns at the first failure. The returned error and order are correct, but the `with_concurrency` doc's "once the batches already in flight have finished" reads as in-flight-only, and a systemic provider failure (e.g. a `Contract` in batch 0) multiplies wasted requests by the batch count. Fix: latch an `abort: AtomicBool` on the first stored `Err` and have workers stop claiming once set (the merge currently `expect`s a result per slot, so fill or skip unfilled slots); alternatively state explicitly that all batches run and only the earliest error is returned.
  - Verification: diff/read anchor — `crates/sag2/src/judge.rs:954-991` (worker loop: no abort check) vs `:1228-1239` (sequential returns at the first `?`); doc `:833-841`.
  - Expected vs observed: expected failure to stop new dispatches after the window drains (per the doc wording); observed each idle worker claims the next batch and calls the transport for it after an earlier batch failed.

- **S-002** Test gaps on the changed behaviour: (a) no test makes two batches fail with distinct errors under concurrency (the "earliest batch in request order wins" merge is the headline invariant and is only exercised indirectly); (b) `with_deadline` is only tested at concurrency 1, so the concurrent Deadline-slot branch (`judge.rs:973-975`) and the `None`-slot-free merge after expiry are untested; (c) `JudgeConfig::retry_total` → `transport()` propagation has no test. Also, the barrier fixture `Barrier::new(overlap)` (`judge_policies.rs:377,467`) turns a regression to a no-op `with_concurrency` into an indefinite hang, not a failure, and the deadline test still passes if the deadline fires before the first send. Fix: add a per-index failing transport test with `with_concurrency(2)`, a `with_concurrency(2).with_deadline(..)` case, a config test; use a timed barrier/join so a sequential regression fails fast.
  - Verification: read/grep anchor — `crates/sag2/tests/judge_policies.rs:350-494` (success + cancel only), `:496-512`, `:564-592`; `crates/sag2-http/src/config.rs:108-118`.
  - Expected vs observed: expected each claimed invariant to have a deterministic failure case; observed error ordering, concurrent deadline and config propagation are unasserted, and the barrier regression mode is a hang.

- **S-003** Two doc claims overstate the implemented bounds. `with_deadline`: "this bounds the whole round, so a search cannot outlive it" contradicts the same paragraph's "a batch already in flight finishes" — a single in-flight HTTP request can outrun the deadline by up to `retry_total` (600 s by default), and a round whose last batch starts before the deadline succeeds after overrunning. `Judge::canceller`: "`BatchedJudge` hands on its transport's handle and round" is true only at concurrency 1; at >1 it composes a `ConcurrentRound` over each worker's round. Fix: reword both to the delivered semantics ("stops starting batches/attempts; in-flight work finishes").
  - Verification: read anchor — `crates/sag2/src/judge.rs:843-851` (deadline doc), `:114-121` (canceller doc), `:1150-1166` (composite handle).
  - Expected vs observed: expected docs to match the "stop starting" contract; observed an absolute round bound is claimed where only dispatch is bounded.

### ⚪ Unconfirmed
_None._

## Source Trace
- Finding ID: S-001 — Source Type: git-diff|read — Source Reference: `crates/sag2/src/judge.rs:954-991`, `:1228-1239`, `:833-841`. Confidence: High (behaviour), Medium (severity as cost/side-effect only).
- Finding ID: S-002 — Source Type: read|grep — Source Reference: `crates/sag2/tests/judge_policies.rs:350-592`; `crates/sag2-http/src/config.rs:108-118`. Confidence: High.
- Finding ID: S-003 — Source Type: read — Source Reference: `crates/sag2/src/judge.rs:114-121`, `:843-851`, `:1150-1166`. Confidence: High.

## Summary
| Severity | Count |
|----------|-------|
| 🔴 Critical | 0 |
| 🟡 Warning | 0 |
| 🟢 Suggestion | 3 |
| ⚪ Unconfirmed | 0 |

**Verdict**: Approve

Runtime evidence note: the B14 tests are read-only reviewed; their pass status is not in the ledger — `Needs L4/PM Acceptance verification` for `concurrent_batches_overlap_and_merge_in_request_order`, `a_deadline_stops_starting_batches_and_reports_itself`, `a_round_cancel_reaches_every_concurrent_worker`, and the two `sag2-http` retry-total tests.
