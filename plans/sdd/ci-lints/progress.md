# Progress — ci-lints (2026-12-04)

Hotfix after the SAG-Wiki borrowings were pushed to `origin/main` (`0f76a5e`): CI run 47339612868 kept the
`clippy` and `supply chain` jobs red. Base `0f76a5e`, branch `fix/ci-clippy-supply-chain`.

## Why they were red

- `clippy`: 13 lint sites under Rust 1.100.0. The audit tree (`680eece`) had none, so all 13 came from the
  SAG-Wiki delivery: 10 by direct edits and 3 as side effects, for example `Corpus::load` becoming dead code.
- `supply chain`, step 1 (`cargo deny`): `Cargo.lock` pinned `pin-project-lite 0.2.17`, yanked on crates.io
  since 2026-02-27. A stale local registry index hides a yank, so the audit's local run passed.
- `supply chain`, step 2 (`third_party.py --check`): `THIRD_PARTY.md` lacked the two crates the delivery
  added, `sag2-mcp` and `sag2-server`.

## Changes

- `8fcf6de` clippy: 13 behaviour-preserving fixes, no `#[allow(clippy::..)]`.
  `sag2-core/src/chunk.rs` (type_complexity, two explicit_counter_loop, manual_ignore_case_cmp);
  `sag2-index/src/build.rs`, `retrieve.rs`, `pool.rs` (two too_many_arguments, parameters grouped into
  private structs); `sag2-cli` `build.rs`, `search.rs`, `update.rs`, `corpus.rs` (dead `Corpus::load` removed);
  `sag2/src/tools.rs`, `sag2/tests/tools.rs`.
- `d900e78` `Cargo.lock`: `pin-project-lite` 0.2.17 -> 0.2.19, the only lock change; `THIRD_PARTY.md`
  regenerated (262 crates); CHANGELOG line.
- `2d47b73` QC suggestions: a mixed-case `DATA:` / `<Svg` resource-marker test; CHANGELOG wrap.

## Verification

Observed by the PM with `CARGO_TARGET_DIR` shared with the primary checkout.

| Check | Head | Result |
|---|---|---|
| clippy, the three CI invocations, Rust 1.100.0 | `d900e78` | exit 0, 0 warnings |
| clippy, workspace all targets, Rust 1.100.0 | `2d47b73` | exit 0, 0 warnings |
| `cargo fmt --all --check`, Rust 1.100.0 | both | exit 0 |
| `cargo +1.88 check --workspace --locked --all-targets` | `d900e78` | exit 0 |
| cargo-deny 0.22.1, fresh registry index and advisory db | `d900e78` | advisories ok, licenses ok, sources ok |
| `python3 tools/ci/third_party.py --check` | `d900e78` | up to date (262 crates) |
| `cargo test --workspace --locked` | `d900e78` | 72 test binaries ok, 0 failed |
| `cargo test -p sag2 --features async --locked` | `d900e78` | 8 ok, 0 failed |
| Gate A | `d900e78` | 221 cases, 221 passed, 0 ulp flips |
| Gate B | `d900e78` | 0 failures |
| Gate C | `d900e78` | 85/85 cases, 242/242 payload bytes, 242/242 digests |
| Gate D | `d900e78` | 0 failures |
| `cargo test -p sag2-core --locked` | `2d47b73` | 11 ok, 0 failed |

`2d47b73` differs from `d900e78` by one new test file and a CHANGELOG rewrap only, so the gates were not
re-run on it.

## QC

`review/qc.md` (single seat, inline mode): **Approve with residuals**. Seven checks confirmed by reading the
source, including that the old loop counter in `chunk.rs` counted characters, so `enumerate()` is equivalent.
Suggestions S-001 (CHANGELOG wrap) and S-002 (no mixed-case marker test) are closed in `2d47b73`.

## Delivery

Fast-forwarded into `main` and pushed to `origin` on 2026-12-04.
