---
report_kind: qc
reviewer: qc-specialist
reviewer_index: 1
plan_id: "N/A"
verdict: "Approve"
generated_at: "2026-12-05"
---

# Code Review Report

## Reviewer Metadata
- Reviewer: @qc-specialist
- Runtime Agent ID: qc-specialist
- Runtime Model: zai/glm-5.4
- Review Perspective: Architecture coherence and maintainability risk, applied to the runtime skill-flag guard and the version bump: first round at 0.2.1, re-review at 0.3.0
- Report Timestamp: 2026-12-05T09:48:18+08:00 (re-review); first round 2026-12-04T23:46:31+08:00 at tip `46e5462`

## Scope
- Changed scope: re-review of the fix delta `46e5462..5c6fc9c`, 5 files, +133/-101. `crates/sag2-cli/src/options.rs` in `1df2109` (test module only); `CHANGELOG.md`, `Cargo.lock`, `Cargo.toml`, `THIRD_PARTY.md` in `5c6fc9c`. The whole branch against `origin/main` changes the same five files, +155/-42.
- Reused evidence: the first-round reads of `.github/workflows/ci.yml`, `README.md`, `tools/ci/third_party.py`, `crates/sag2-cli/Cargo.toml`, `src/verify.rs`, `src/verify/support.rs`, `tests/build_search.rs`, `tests/verify_gate.rs`, `crates/sag2-index/src/open/decide.rs` and `crates/sag2-index/src/build.rs`; none of those files is in the delta. Nothing was rerun. The re-review package equals git: its three full diffs match `git diff --no-prefix 46e5462..5c6fc9c` for `CHANGELOG.md`, `Cargo.toml` and `options.rs` apart from one trailing blank line, and its changed-lines block and stat block are identical (`diff`).
- plan_id: N/A — Feature / scope label: release-0.3.0
- Review range / Diff basis: delta under re-review `46e5462..5c6fc9c`; full branch `origin/main` (`c246ada`) .. tip `5c6fc9c`
- Working branch (verified): release/0.3.0
- Review cwd (verified): /home/pop/AI/code/sag2/sag2-rs.worktrees/release-0.2.1
- Files reviewed: 5 changed files
- Truncated coverage: the body of the `[0.3.0]` changelog section (`CHANGELOG.md:19-427`, identical in both rounds) was scanned by sub-heading and keyword and read only at lines 298-346 and 400-427. The `Added` (21-297) and `Reference divergences` (347-399) entries were not read one by one, so their accuracy is not reviewed. With 0.3.0 a minor bump, a further source break inside that section would still be within the convention. The third-party rows of `THIRD_PARTY.md` and the unchanged gate tests of `sag2-cli` were not re-reviewed.
- Commit range: `1df2109`, `5c6fc9c`, identical to the re-review delta (`git merge-base origin/main HEAD` is `c246ada`, `HEAD` is `5c6fc9c`).
- Analysis methods: git-diff, git-show, git-grep, read. No build, test, lint or format run; the seat is read-only by contract.

## Evidence by Assignment Item (first round, tip `46e5462`)

Kept as the record the three first-round findings rest on. Versions and line numbers are those of tip `46e5462`. Where they differ from tip `5c6fc9c`, the Re-review (0.3.0) section and the sections after it are the current state.

**1. `crates/sag2-cli/src/options.rs`: the skill-flag guard**

Strictness against the previous test (`c246ada:crates/sag2-cli/src/options.rs:376-397` vs tip `:376-437`)
- Flag extraction is the same code: `split_whitespace`, `trim_matches`, `strip_prefix("--")` with an alphabetic first character, then `usage.contains(flag)` (`:421-429`, unchanged context in the diff). `usage` is built from the same two constants (`:445`). The only input change is `include_str!` to `read_to_string` of the same path; neither `skills/sag2/references/parameters.md` nor the `USAGE` constants are in the diff.
- Unknown flag: before `assert!(unknown.is_empty(), "… names flags the CLI usage does not: {unknown:?}")`; now `Err` with the same message (`:433-435`), which the test turns into `panic!("{message}")` (`:446-450`). Same failure.
- File missing where the marker is present: `Err("failed to read <path>: …")` (`:406-408`), so the test fails.
- All of that is conditional. Three `return Ok(None)` lines come first (`:390`, `:394`, `:399`), and the real-repository test discards the resulting `Ok(false)` (`:446-450`). See S-001.

Where each branch is reachable
- Real checkout, this worktree included: `CARGO_MANIFEST_DIR` is `<root>/crates/sag2-cli`, the leaf is `sag2-cli`, its parent is `crates`, and `<root>/Cargo.toml` contains `[workspace]` (`Cargo.toml:1`) and `"crates/sag2-cli"` (`Cargo.toml:9`). The strict branch is taken; the worktree's own path does not matter.
- CI: every job of `.github/workflows/ci.yml` uses a plain `actions/checkout`; there is no `sparse-checkout`. The `gates` job checks out under `sag2-rs` (`ci.yml:152`), which keeps the same relative layout. `cargo test --workspace --locked` (`ci.yml:79`) therefore takes the strict branch.
- Reachable after an ordinary change: renaming `crates/` or `crates/sag2-cli/`, or a root manifest that stops spelling `"crates/sag2-cli"` literally (for example `members = ["crates/*"]`), turns the guard into a green no-op with no signal (S-001).
- Unpacked `.crate`: the strict branch needs `<X>/crates/sag2-cli` with `<X>/Cargo.toml` holding both literals. Cargo's own layouts never have that shape (`registry/src/<index>/sag2-cli-0.2.1`, `target/package/sag2-cli-0.2.1`, `vendor/sag2-cli`), so they pass through. A hand-made re-homing into that shape fails closed with the missing-file `Err`; it cannot pass silently. So no: not in a cargo-produced package.

Compile-time references outside `crates/sag2-cli`
- `include_str!`, `include_bytes!`, `include!`: none at tip (`git grep` on `46e5462` returns nothing under `crates/sag2-cli`; at `c246ada` there was exactly one, `options.rs:382`). `crates/sag2-cli/Cargo.toml` declares no `build =` script.
- What remains are compile-time path strings and runtime joins that compile anywhere and matter only when tests run: `src/verify/support.rs:48` (the module is `#[cfg(test)]`, `src/verify.rs:33-34`) and `tests/verify_gate.rs:286`, both `concat!(env!("CARGO_MANIFEST_DIR"), "/../../golden")`; and `tests/build_search.rs:437-440`, `Path::new(env!("CARGO_MANIFEST_DIR")).join("../../golden")`. In a packaged crate those tests then fail at run time, which `README.md:697-699` documents, with `SAG2_SKIP_GOLDEN=1` (`tests/build_search.rs:448-452`) as the opt-in.
- Sibling crates: one grep over `crates/` for `include*!` with a `../` path, `CARGO_MANIFEST_DIR"), "/..` and `include*!(concat!` finds only those two `sag2-cli` constants. The `sag2-core` includes point at its own `data/` and `OUT_DIR`. No other crate has the defect class.

`tempfile` and the new unit test (`:453-477`)
- `tempfile` is already a dependency: `crates/sag2-cli/Cargo.toml:29` (`tempfile = "3"` under `[dependencies]`) and `Cargo.lock:1647`. No manifest change was needed. Pre-existing and outside the diff: it is a regular dependency although only `cfg(test)` code in this crate uses it.
- The second half of the test is a real fail-closed assertion: marker present and file missing gives an `Err` naming `parameters.md`.
- The first half echoes the implementation: a random temporary directory passes at the first `return Ok(None)` (`:390`) because of its name. Its message says "without a workspace root or skills/", but neither is consulted. The marker paths at `:394` and `:399` have no coverage, and no test shows the strict branch working with a present file (`Ok(true)`, or the unknown-flag `Err`). See S-002.

**2. Version bump**

| Carrier | Observed at tip |
|---|---|
| `Cargo.toml:19` | `[workspace.package] version = "0.2.1"` |
| `Cargo.toml:32-37` | six intra-workspace requirements at `"0.2.1"` (`sag2-json`, `sag2-rank-sys`, `sag2-core`, `sag2-index`, `sag2`, `sag2-http`) |
| `Cargo.toml:3-16`, `crates/*/Cargo.toml:4` | 12 members, each `version.workspace = true`; no other literal intra-workspace requirement exists (`0.2.1` occurs in no other manifest) |
| `Cargo.lock:1609, 1626, 1635, 1652, 1664, 1680, 1696, 1704, 1712, 1721, 1728, 1739` | the same 12 packages at `0.2.1`; the diff changes only those 12 `version =` lines, with no checksum, source or dependency-list line touched. At `c246ada` the lock had 13 `version = "0.2.0"` lines; the thirteenth is `foldhash` (`Cargo.lock:436`), which is untouched |
| `THIRD_PARTY.md:210-221` | the same 12 crates as `path` rows at `0.2.1`; only those 12 rows changed. The file is generated by `tools/ci/third_party.py` (`render`, `:120-133`, one row per package from `cargo metadata --locked --all-features`) and CI runs `--check` (`ci.yml:359`). The rows are what that render emits for a path package at 0.2.1 (inferred, not executed) |
| `CHANGELOG.md:19` | `## [0.2.1] - 2026-12-04`, in a hunk with the same header and position as the one `92bfdcd` used for `## [0.2.0] - 2026-11-22` (`@@ -16,6 +16,8 @@`, inserted after `## [Unreleased]` and its blank line). `[Unreleased]` is left empty, as it was by `92bfdcd`. The diff is +2 lines, so no entry was edited; `[0.2.0]` now begins at `:428`. The file has no link-reference block, so none needs adding |
| Other carriers | `git grep -F 0.2.0` at tip, outside `Cargo.lock` and `plans/`, finds three lines: `CHANGELOG.md:428` (the 0.2.0 heading), `THIRD_PARTY.md:97` (`foldhash 0.2.0`), `crates/sag2-index/src/open/decide.rs:727`. Run-time version reporting reads `env!("CARGO_PKG_VERSION")` (`crates/sag2-index/src/open.rs:165`, `crates/sag2-mcp/src/lib.rs:423`) and follows the bump by itself. This clone has no tag matching `v0.*`, so no tag was missed |

`crates/sag2-index/src/open/decide.rs:727`: the reading is confirmed. The literal is inside `#[cfg(test)] mod tests` (`:361-362`), in `incompatible_version_is_rejected_by_every_policy` (`:716-743`), and is paired with the test constants `sag2_rs_version: "0.1.0"` (`:391`, `:443`). "0.2.0" stands for a version other than the recorded one. Neither literal is tied to the workspace version, the pair still differs after the bump, and nothing there should change.

What the `[0.2.1]` heading releases is a separate question from where it sits: see W-001.

**3. Nothing outside the stated scope**

- `git diff --name-status c246ada..46e5462`: five modified files, nothing added or removed. No file under `golden/`, no other crate.
- `e4ac1dd` touches only `options.rs`, and its hunks lie inside `mod tests` (`:376-477`). `46e5462` touches the four release files only.
- No dependency change: the lock diff is the 12 version lines (above), and `THIRD_PARTY.md`'s third-party rows are unchanged.
- `git status --porcelain` shows only the untracked review package.

## Findings

### 🔴 Critical
None.

### 🟡 Warning
None.

### 🟢 Suggestion
None.

### ⚪ Unconfirmed
None. The evidence channel was intact; run-time items are listed below.

## Source Trace
None. No finding is open at tip `5c6fc9c`. The sources of the first-round findings W-001, S-001 and S-002 are named in the Re-review (0.3.0) section and in the first-round evidence above.

## Could not confirm without running code
- That the reworked test module compiles. This is reasoned from types only: the `Option<&OsStr>` comparison at `options.rs:403`, `Path` and `PathBuf` being in scope through `use super::*` from `options.rs:3`, and the `PartialEq` derive on `SkillFlagGuard` (`:378`).
- That the guard returns `Checked` in a checkout. This is inferred from the reference file and both `USAGE` constants being outside both rounds' diffs; the test's result on main is not known to this seat.
- That a real package copy is named `sag2-cli-0.3.0` and resolves `CARGO_PKG_VERSION` to `0.3.0` there. This rests on cargo's layout; no `cargo package` or `publish --dry-run` output was inspected.
- That rustfmt accepts the layout and that clippy is silent on the new code. The layout is rustfmt-shaped and no lint is visible by reading.
- That `tools/ci/third_party.py` reproduces the committed `THIRD_PARTY.md` byte for byte. The 12 rows' name and version parity and the unchanged remaining rows were checked, not the tool's output.
- That `--locked` accepts the lock after the bump.
- `file_name()` on the fixture paths on Windows, which the CI test matrix includes.

## Needs PM verification
The W-001 decision is settled: the release is 0.3.0. What follows is still the PM's to supply. Commands are the CI ones from `.github/workflows/ci.yml`; none was run by this seat.

1. `cargo fmt --all --check` on 1.100.0.
2. `cargo clippy --workspace --all-targets --locked -- -D warnings` on 1.100.0, which covers the four new unit tests.
3. `cargo test --workspace --locked`, and in particular `cargo test -p sag2-cli --bin sag2-cli` for `the_packaged_skill_documents_flags_the_cli_has` (expected to check, not skip, in a checkout) and the four guard tests at `options.rs:456-509`.
4. `cargo build --workspace --locked` on 1.88 (the MSRV job), which also proves that `--locked` accepts the bumped lock.
5. The packaged-crate proof: the unpacked `sag2-cli-0.3.0` builds its test suite, and `the_packaged_skill_documents_flags_the_cli_has` passes there through the skip. This is the run-time check of the directory name the skip relies on.
6. `python3 tools/ci/third_party.py --check`.
7. Publish order: the six intra-workspace dependencies at 0.3.0 (`Cargo.toml:32-37`) before the crates that require them (`sag2-cli`, `sag2-mcp`, `sag2-server`). The diff cannot show it.
8. `mstar qc validate-report plans/sdd/release-0.3.0/review/qc.md`: not run by this seat, whose contract limits it to file reads and git.

## Re-review (0.3.0)

Process record for the fix delta `46e5462..5c6fc9c`: what was re-checked and how each first-round finding stands. Line numbers are at tip `5c6fc9c` unless a commit is named. The tally is the one under Summary.

- **W-001 — Closed.** The release is now the minor bump the finding asked for, and every carrier moved with it.
  - `CHANGELOG.md:19` reads `## [0.3.0] - 2026-12-05`. `## [Unreleased]` (`:17`) is followed by one blank line and that heading, so it is empty.
  - No entry was edited in either round. Against `origin/main` the changelog diff is the heading and its blank line only (`git diff --numstat origin/main..HEAD -- CHANGELOG.md` is `2 0`), and the delta replaced that one heading line. No `[0.2.1]` heading remains; the next heading is `## [0.2.0] - 2026-11-22` (`:428`).
  - The breaks the finding cited are unchanged and now sit under a minor bump: `BuildError::Cancelled` (`:183`), the `async` feature no longer enabling `futures-core` (`:300-302`), and `BuildError` gaining variants without `#[non_exhaustive]` (`:420-422`; `crates/sag2-index/src/build.rs:86-87`). `CHANGELOG.md:3-6` allows a minor bump to break source compatibility, as the 0.2.0 release commit `92bfdcd` assumed.
  - The version carriers are checked under point 4 below, so the finding is closed on evidence and not on the version decision alone.
- **S-001 — Closed.** The guard is fail-closed outside a package copy.
  - The only skip is `options.rs:402-405`: `manifest_dir.file_name() == Some(OsStr::new(concat!("sag2-cli-", env!("CARGO_PKG_VERSION"))))`. No other early return is left, and nothing reads a manifest, a parent directory or a literal any more. Every other directory reaches `:406-408`, where a reference that cannot be read is an `Err`.
  - Pass-through from the repository or CI: not reachable. It needs a crate directory literally named `sag2-cli-0.3.0`. The repository's is `crates/sag2-cli` (`Cargo.toml:9`), and CI checks out the same layout with a plain `actions/checkout` (`ci.yml:72-79`, `:152`). A renamed `crates/`, a moved crate or a rewritten root manifest now fails loudly instead of passing.
  - Strict branch from a package copy: not reachable in cargo's layouts. `target/package/sag2-cli-0.3.0` and `registry/src/<index>/sag2-cli-0.3.0` have that leaf, and the packaged crate resolves `CARGO_PKG_VERSION` to `0.3.0`. A copy renamed any other way (cargo's plain `vendor/sag2-cli`, a manual rename) takes the strict branch and fails with the unreadable-reference error, which is the closed direction.
  - In the repository the guard is as strict as the original test. The extraction loop is the same text (`options.rs:409-418`; `c246ada:crates/sag2-cli/src/options.rs:384-393`), an unknown flag gives the same message (`:422-424`), and a missing reference is an `Err` (`:406-408`). The real-repository test (`:449-454`) panics on either `Err`, as the original `assert!` did (`c246ada:crates/sag2-cli/src/options.rs:394-397`).
- **S-002 — Closed.** Four tests assert four distinct outcomes, and each can pass only through the branch its message names.
  - `a_package_copy_passes_the_skill_flag_guard_through` (`:456-467`) asserts `Ok(SkillFlagGuard::Skipped)`, which only `:403-405` produces. No file is read before that check, so the directory's name is the only reason it can pass.
  - `a_skill_flag_the_usage_lacks_fails_the_guard` (`:469-484`) asserts an `Err` containing `--no-such-flag`. Only the unknown-flag message (`:422-424`) names a flag; the read error carries only a path. `USAGE` (`:245`) has `--index` and `--query` and lacks `--no-such-flag`, so that flag is the one unknown.
  - `a_skill_reference_the_usage_covers_is_checked` (`:486-496`) asserts `Ok(SkillFlagGuard::Checked)`, which only `:419-420` produces, after a successful read with an empty unknown list. `Skipped` would not satisfy it.
  - `a_checkout_without_the_skill_reference_fails_the_guard` (`:498-509`) asserts both "failed to read" and "parameters.md", which only the read error (`:407-408`) contains.
  - Each test uses its own temporary directory and a reference it writes itself, so none depends on the real checkout or on test order. Together they pin that a `crates/sag2-cli` directory is strict, which is the proof S-001 asked for.
- **Point 4, version completeness at 0.3.0: complete.** `Cargo.toml:19` and the six requirements at `:32-37` read `0.3.0`. Against `origin/main` the lock diff is exactly 12 lines, `-version = "0.2.0"` to `+version = "0.3.0"`, for the 12 members (`Cargo.lock:1609` to `:1739`); no checksum, source or dependency line moved. `THIRD_PARTY.md:210-221` holds the same 12 crates at `0.3.0`, and those are the only changed rows. No carrier of the workspace version is left at 0.2.x. Outside `Cargo.lock` and `THIRD_PARTY.md` the remaining `0.2.x` strings are the `## [0.2.0]` heading (`CHANGELOG.md:428`), the `pin-project-lite` mention (`:344`) and the test stand-in `crates/sag2-index/src/open/decide.rs:727`; the only exact `0.2.1` left anywhere is `fxhash` and `windows-link`.
- **Point 5, scope: clean.** `git diff --name-status 46e5462..5c6fc9c` lists the five files and nothing else. `1df2109` touches `options.rs` only, inside `mod tests` (`:240-243`, `:377-509`); `5c6fc9c` touches the four release files. Against `origin/main` the branch changes the same five files: no golden file, no other crate, no dependency change.
- **New findings: none.**
- Note, not a finding: the branch history keeps `46e5462 chore: release 0.2.1`, a version that was never published. The tree carries no 0.2.1; whether to squash is the PM's choice.

Final verdict: Approve, as recorded on the verdict line under Summary. The run-time checks under "Needs PM verification" are still the PM's to supply; none was run by this seat.

## Summary
| Severity | Count |
|----------|-------|
| 🔴 Critical | 0 |
| 🟡 Warning | 0 |
| 🟢 Suggestion | 0 |
| ⚪ Unconfirmed | 0 |

**Verdict**: Approve — W-001, S-001 and S-002 are closed on the evidence under Re-review (0.3.0), and no finding is open. The run-time checks under "Needs PM verification" remain the PM's to supply.
