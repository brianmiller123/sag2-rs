# Progress — release-0.3.0 (2026-12-05)

Release of the nine publishable crates to crates.io as 0.3.0. Base `origin/main` (`c246ada`), branch
`release/0.3.0`. A hotfix path, not an iteration: one implementer round of preparation, a rework round for
the QC findings, single-seat QC.

## Why

- 0.2.0 (published 2026-11-22) is behind `main`; the same version cannot be uploaded twice.
- `sag2-http`, `sag2-mcp` and `sag2-server` had never been published.
- A test in `sag2-cli` included `skills/sag2/references/parameters.md` from outside the crate directory
  (`b55be3d`), so the published crate's test suite could not compile.

## Decision: 0.3.0, not 0.2.1

The first round prepared 0.2.1, as asked. QC's first review (W-001) found that the same changelog section
documents source-compatibility breaks: `BuildError` gains `WalBeside` and `WalMode` without
`#[non_exhaustive]`, and the `async` feature no longer enables `futures-core`. The CHANGELOG's own
convention releases those as a minor bump. The user chose 0.3.0 on 2026-12-05. 0.2.1 was never published;
the history keeps the superseded `chore: release 0.2.1` commit.

## Changes

- `e4ac1dd`, `1df2109`: the skill flag guard in `crates/sag2-cli/src/options.rs` reads the reference at run
  time and skips only in a package copy (a directory named `sag2-cli-<version>`); everywhere else it is
  strict. Four unit tests cover the four outcomes.
- `46e5462`, `5c6fc9c`: version 0.2.1, then 0.3.0, in `Cargo.toml`, `Cargo.lock` and `THIRD_PARTY.md`;
  CHANGELOG heading `## [0.3.0] - 2026-12-05`.

## Verification

Observed by the PM on `5c6fc9c`, with `CARGO_TARGET_DIR` shared with the primary checkout.

| Check | Result |
|---|---|
| clippy, the three CI invocations, Rust 1.100.0 | exit 0, 0 warnings |
| `cargo fmt --all --check`, Rust 1.100.0 | exit 0 |
| `cargo +1.88 check --workspace --locked --all-targets` | exit 0 |
| `cargo test --workspace --locked` | 73 test binaries ok, 716 passed, 0 failed |
| `cargo test -p sag2 --features async --locked` | 8 test binaries ok |
| `python3 tools/ci/third_party.py --check` | up to date (262 crates) |
| publish dry-runs, 0.3.0: `sag2-json`, `sag2-rank-sys`, `sag2-core` | exit 0 each |
| Gate A | 221 cases, 221 passed, 0 ulp flips |
| Gate B | 0 failures |
| Gate C | 85/85 cases, 242/242 payload bytes, 242/242 digests |
| Gate D | 0 failures |
| package contents, nine crates | every `include_str!` and `include_bytes!` target is inside its package; no compile-time reference outside `crates/sag2-cli` |

Not verifiable before the upload: the other six crates. `cargo publish` resolves each packaged crate against
the registry, so a crate with an unpublished dependency cannot be dry-run. Each one is verified by its own
publish step; `sag2-cli` is additionally unpacked outside the repository and its tests compiled there
before it is uploaded.

## QC

`review/qc.md`, single seat. First review at `46e5462`: Request Changes, with W-001 (Major, the version),
S-001 (Minor, the guard could pass through inside the repository) and S-002 (Suggestion, a unit test that
echoed the implementation). Re-review at `5c6fc9c`: Approve, all three closed. `mstar qc
validate-report` was not run; the CLI is not installed on this machine.

## Publish

Published to crates.io on 2026-12-05, one crate at a time with `cargo publish -p <crate> --locked
--registry crates-io` (the machine's cargo config replaces crates.io with a mirror, which cannot be
uploaded to), waiting for the mirror between crates because dependency resolution goes through it.

| Order | Crate | Published (+08:00) | Attempts | Package, compressed |
|---|---|---|---|---|
| 1 | `sag2-json` | 09:54:15 | 1 | 2.2 MiB |
| 2 | `sag2-rank-sys` | 09:54:20 | 1 | 180 KiB |
| 3 | `sag2-core` | 09:54:29 | 1 | 2.6 MiB |
| 4 | `sag2-index` | 09:55:21 | 1 | 261 KiB |
| 5 | `sag2` | 09:55:35 | 1 | 84 KiB |
| 6 | `sag2-http` | 09:55:51 | 1 | 66 KiB, first release |
| 7 | `sag2-mcp` | 09:55:57 | 1 | 19 KiB, first release |
| 8 | `sag2-server` | 09:56:06 | 1 | 24 KiB, first release |
| 9 | `sag2-cli` | 09:57:08 | 1 | 129 KiB |

Times are the `created_at` stamps of the 0.3.0 versions on crates.io. Every upload passed cargo's own
verification build on the first attempt; the mirror picked up each crate within about 20 seconds.

`sag2-cli`, before its upload: packaged from `main`, unpacked as `sag2-cli-0.3.0` outside the repository,
dependencies resolved from the registry. `cargo test --no-run` exit 0 (four test executables);
`options::tests` 9 passed, including `the_packaged_skill_documents_flags_the_cli_has`. Every unit test of
the binary there gives 36 passed and 11 failed: the `verify::gate_b`, `gate_c` and `gate_d` tests read the
repository's `golden/` directory at run time. That predates this release and is not fixed; the package
compiles, and those tests need the repository.
