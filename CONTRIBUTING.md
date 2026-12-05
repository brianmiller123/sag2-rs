# Contributing

This repository is the Rust port of the SAG2 retrieval core, certified byte for byte
against the Python reference. The design authority is `../SAG2-Rust-移植设计.md`; the record
of API-visible changes is [`CHANGELOG.md`](CHANGELOG.md); an agent session starts at
[`AGENTS.md`](AGENTS.md). Every rule below is stated here once — `AGENTS.md` links to the
sections and collects the exact commands.

## Toolchains

- **Build and test with Rust 1.100.0** — `cargo +1.100.0 …`. Every CI job but `msrv` runs on
  exactly that toolchain (`toolchain: '1.100.0'` in `.github/workflows/ci.yml`). The repository
  carries no `rust-toolchain.toml`, so the toolchain goes on the command line.
- **MSRV is 1.88** (`rust-version = "1.88"` in the workspace `Cargo.toml`); the `msrv (1.88)`
  job builds the workspace on it. Do not lower the declaration without repeating the build the
  README's "MSRV" section describes, and do not raise it for convenience: a compiler newer than
  the MSRV is a certification change. The installed MSRV toolchain is named `1.88` — never
  `+1.88.0`, which makes rustup install a second toolchain.
- **Python**, for the differential checker, the comparators and the exporter only: the
  `differential-golden` job pins CPython 3.10.22 — a 3.10 like the certification host's 3.10.18,
  which has no build for the runner's Ubuntu 26.04 — and the exporter refuses an interpreter
  below CPython 3.12. No gate runs Python: the `gates A-D` job installs none.

## Setup

1. Install both toolchains: `rustup toolchain install 1.100.0 1.88`.
2. Clone the reference, `Zleap-AI/SAG-Benchmark`, to `../SAG-Benchmark` — the sibling path
   `verify` reads by default — and check out the commit `golden/manifest.json` certifies:

   ```sh
   jq -r .reference.commit golden/manifest.json   # read it
   git -C ../SAG-Benchmark checkout <that commit>
   ```

   Any other revision is a different contract. The checkout is read-only: never edit a file or
   commit there.

3. For the differential harness, a virtualenv with the reference's own pins
   (`../SAG-Benchmark/sag2/requirements.txt`) under CPython 3.10.18 — the certification host's
   interpreter, carrying the reference's packages although the reference declares
   `requires-python = ">=3.11"`: the harness runs the reference with stubs (`tiktoken`, `pyuca`)
   and a backport of `hashlib.file_digest`, a documented deviation of the certification
   instrument (`tools/differential/README.md`, "Reference environment"). For the exporter, the pins
   the README's "Gate A" section lists, under CPython 3.12 or newer.

## Build

```sh
cargo +1.100.0 build --workspace --locked
cargo +1.100.0 build -p sag2 --no-default-features --locked   # the BM25-only build
cargo +1.88 build --workspace --locked                         # the MSRV build
```

`--locked` everywhere: `Cargo.lock` is committed, and a change to it is part of the change. The
`feature matrix` job also builds seven members without default features — `sag2-json`,
`sag2-core`, `sag2-rank-sys`, `sag2-index`, `sag2`, `sag2-cli` and `sag2-linktest`, not
`sag2-http`, `sag2-bench` or `sag2-unicode-tool` — and `sag2` with `async`, with no default
features, and with both.

## Test

```sh
cargo +1.100.0 test --workspace --locked
cargo +1.100.0 test -p sag2 --features async --locked
cargo +1.100.0 test --locked -p sag2-core --features lindera --test lindera_dictionary
cargo +1.100.0 test --locked -p sag2-index --features lindera --test expansion_words
```

The `test` job runs the first on Linux, macOS and Windows and the `async` one on Linux only
(`ci.yml`'s `if: runner.os == 'Linux'`); the `multilingual fixture` job runs the fixture
`crates/sag2-index/tests/multilingual.rs` and the two lindera targets. The `test` job captures
its `cargo test` output and, when the step fails or its 30-minute limit stops it, republishes what
the capture knows as annotations on the job — each failing test with its panic site and message,
or the tests that never finished (`tools/ci/annotate_test_log.py`): a job log needs admin rights on
the repository, a check's annotations do not.

### Format and lint

The `fmt` and `clippy` jobs' exact commands:

```sh
cargo +1.100.0 fmt --all --check
cargo +1.100.0 clippy --workspace --all-targets --locked -- -D warnings
cargo +1.100.0 clippy -p sag2 --features async --all-targets --locked -- -D warnings
cargo +1.100.0 clippy -p sag2 --no-default-features --all-targets --locked -- -D warnings
```

### The `#[ignore]` convention

A test carries `#[ignore = "<reason>"]` only when the checkout cannot supply what it needs, or
when it measures instead of checking; the reason is written in the attribute, never only in a
comment. The inventory is `grep -rn 'ignore =' crates`, and today it is:

- `a_real_dictionary_segments_into_words` and `a_real_dictionary_drives_the_profile_pipeline`
  (`crates/sag2-core/tests/lindera_dictionary.rs`), and
  `a_real_ipadic_dictionary_yields_word_candidates`
  (`crates/sag2-index/tests/expansion_words.rs`), need a compiled ipadic directory in
  `SAG2_DICT_DIR` — about 10.5 MB, too large to commit.  Run them on request:

  ```sh
  SAG2_DICT_DIR=/path/to/ipadic \
    cargo +1.100.0 test -p sag2-core --features lindera --test lindera_dictionary -- --ignored
  SAG2_DICT_DIR=/path/to/ipadic \
    cargo +1.100.0 test -p sag2-index --features lindera --test expansion_words -- --ignored
  ```

- `chunk_grouping_timing` (`crates/sag2-core/src/chunk.rs`) is a measurement, not a check.

- four `verify` unit tests replay the golden through a live engine:
  `gate_b_expansion_records_each_seeded_difference`,
  `compare_queries_records_each_seeded_difference` and
  `compare_expansion_hits_records_each_seeded_difference` (`crates/sag2-cli/src/verify/gate_b.rs`),
  and `compare_index_records_each_seeded_difference` (`gate_d.rs`).  The golden's score bits come
  from the `log` of the glibc Linux host that recorded it; another libm lands one ULP away, and the
  comparator records that as a difference, so the four carry
  `#[cfg_attr(not(all(target_os = "linux", target_env = "gnu")), ignore = "…")]` and run where the
  golden was recorded.  `gate_b_expansion_records_each_seeded_difference` also symlinks the golden
  and is `#[cfg(unix)]`, so it is absent on Windows.  `-- --ignored` runs one on either unix host,
  where the target compiles, and shows the flips.

No other test carries `#[ignore]`, conditionally or not.  A feature-gated target runs only with its feature — the
`async` tests (`crates/sag2/tests/async_api.rs` is gated on `async` and `tiktoken`) and the
`lindera` ones.  The Japanese segmentation tests need no dictionary: `lindera_dictionary` and
`expansion_words` compile the committed source in `crates/sag2-core/tests/data/ipadic-mini/`
with lindera's builder before they run, which is what the `multilingual fixture` job does.

## The gates

Gates A–D byte-certify the default pipeline against the reference on the committed `golden/`
fixtures. `sag2-cli verify` is the tool — `crates/sag2-cli/README.md` lists the flags, and the
README's "Gate A" to "Gate D" sections say what each gate compares. These are the `gates A-D`
job's exact commands, from the repository root (`--golden` is relative to the working
directory):

```sh
cargo +1.100.0 run --locked -p sag2-cli -- verify --gate A --golden golden/
cargo +1.100.0 run --locked -p sag2-cli -- verify --gate B \
    --fixtures sortkeys,expansion --golden golden/
cargo +1.100.0 run --locked -p sag2-cli -- verify --gate C \
    --fixtures search,journal --golden golden/
cargo +1.100.0 run --locked -p sag2-cli -- verify --gate D \
    --fixtures tokenizer,chunks,index --golden golden/
```

`verify` reads the reference scripts through `--reference`, default `../SAG-Benchmark/sag2/scripts`;
pass the flag when the sibling checkout lives elsewhere. It exits `0` when every case matches,
`2` on a comparison failure and `3` when the golden cannot be trusted.

The contract these gates enforce is stated once, in
[`AGENTS.md`](AGENTS.md#the-certification-contract), and binds every contributor.

### The golden refresh rule

A golden is regenerated by its exporter, never edited, and only for a deliberate change of what
it records — by the contributor whose change moves it, in the same commit:

- an index-format change moves `crates/sag2-bench/golden/synthetic-2000.tsv` with it
  (`crates/sag2-bench/README.md`, "CI determinism gate": the refresh command, and the
  machine-dependent lines that never enter the golden);
- a deliberate change of the reference's recorded surfaces follows `tools/differential/README.md`,
  "Refresh protocol": regenerate against the reference checkout, diff the result against the
  committed files, run the checker and its suite, and commit the golden and the manifest
  together;
- `golden/` itself is regenerated by `python tools/export_golden.py --all` under the README's
  "Gate A" recipe; its `manifest.json` records the versions that produced it, and the reference
  commit the `gates A-D` job checks out.

### The gates' own tests

`crates/sag2-cli/tests/verify_gate.rs` drives `verify` to exit `2` for each gate from a perturbed
temporary golden (placeholder reference scripts, so it needs no reference checkout). The Python
instruments have suites that need no build and no reference:
`python3 tools/ci/test_compare_bench.py`, `python3 tools/ci/test_annotate_test_log.py`,
`python3 tools/differential/test_ci_check.py`,
`python3 tools/differential/test_query_comparator.py` and
`python3 tools/differential/test_judge_comparator.py`, all run by the `differential-golden` job.

## The exporter's test

`tools/test_export_golden_journal.py` is the exporter's test (`tools/export_golden.py`'s journal
functions). No CI job runs it — the workflow's Python is 3.10.22 and the exporter needs CPython
3.12 — so run it before a pull request that touches the exporter:

```sh
python3.12 -m unittest discover -s tools -p 'test_*.py'
```

Under CPython 3.10 the discovery prints `OK (skipped=1)`: the exporter test skips itself there,
so a green 3.10 run is not evidence.

## CI

`.github/workflows/ci.yml` runs `fmt`, `clippy`, the supply chain, the feature matrix, `msrv`,
`gates A-D`, `differential golden`, `bench determinism` and the three-OS `test` matrix (Ubuntu,
macOS and Windows, `cargo test --workspace --locked`, 30-minute bound).  A failing test is
reported as a check-run annotation, because a job log needs repository admin rights.

Platform rules, in one place:

- **The golden's score bits belong to the platform that recorded them.** `verify` compares the
  `bm25_score_bits` the Rust port computes with the golden's, and the golden was exported on a
  glibc Linux host — the reference's `log`, then the port's, is glibc's.  Another libm lands one
  ULP away, and the comparator reports a bit difference as a `flip`, which fails a gate.  So the
  golden replays run on `target_env = "gnu"` Linux: `gates A-D`, `differential golden`, the
  `verify` unit tests and `verify_gate` take that condition.  `cargo test -p sag2-cli --bin
  sag2-cli -- verify::` and `--test verify_gate` are the Linux proof; `-- --ignored` opens the
  unit tests elsewhere to show the flips.
- **`differential golden` pins CPython 3.10.x.** Every 3.10 release carries Unicode 13.0.0, the
  database of the golden's exporter, and `tools/differential/ci_check.py`'s `EXPECTED_PYTHON`
  records the exporter's 3.10.18; the job uses `3.10.22` because `actions/python-versions` has no
  3.10.18 build for Ubuntu 26.04.  A native macOS or Windows job cannot run the comparison for the
  same `log` reason as above; a container or a Linux runner is what makes it portable.
- **Windows compiles what it can run.** The suites that need `std::os::unix::fs::symlink`
  (`gate_b`'s expansion replay, the walk and dictionary tests) are `cfg(unix)`, so the Windows job
  builds and runs the rest instead of failing the build; `verify_gate` is narrower (it also needs
  the recording platform, above), so it compiles nowhere off glibc Linux either.
- **The Windows archiver is the toolchain's.** `sag2-rank-sys`'s build script calls GNU `ar`,
  `llvm-ar` or MSVC `lib.exe` with each one's own syntax, and names the archive `libsag_rank.a`
  or `sag_rank.lib`; MSVC needs the `.lib` name to link.

## Supply chain

Every dependency change carries its records; the `supply-chain` job checks them with
`cargo deny --locked check advisories licenses sources` and then
`python3 tools/ci/third_party.py --check`.

- **`Cargo.lock` moved** — regenerate `THIRD_PARTY.md` with `python3 tools/ci/third_party.py`
  and commit it in the same change; `--check` exits 1 on the difference. A Dependabot `cargo`
  pull request (`.github/dependabot.yml`, weekly) fails the job until someone has done so.
- **A new licence in the graph** — its entry in `deny.toml`'s `[licenses].allow`, in the
  comment named with a crate that needs it and offers no other licence in the list.
- **An advisory** — a bumped crate under a RustSec advisory fails the `cargo deny` step, and the
  policy is no new `ignore` entry. The one recorded entry is `RUSTSEC-2026-0459`, with its
  reason in `deny.toml`; a bump that makes it stop matching fails with `advisory-not-detected`
  until the entry is deleted, because `unused-ignored-advisory = "deny"` makes a stale ignore an
  error rather than a leftover.
- **A workflow action** — every `uses:` in `.github/workflows/ci.yml` is pinned to a commit SHA
  whose comment names the ref it was resolved from, and a new action is pinned the same way.
  Dependabot's `github-actions` ecosystem proposes pin updates; each is reviewed against the ref
  its comment names.

## What a pull request must show

- **Scoped verification**: the commands you ran, from the repository root, and the line or exit
  status of each that carries the claim — the test count, the gate's summary, the comparator's
  verdict. "Tests pass" is not evidence, and a change scoped to one crate does not need the
  whole matrix run locally; the jobs above run it.
- **Evidence logs**: the output of those commands kept as files and named by path in the
  request — beside the plan's records under `../plans/sdd/<plan-id>/evidence/` when the change
  belongs to a plan, attached to the request otherwise. A log names its command and its exit
  status.
- **The fix tag**: a commit that closes an audit finding ends its subject with the finding's tag,
  `(#fix-NNN)`; several tags are separated by a space (`(#fix-019 #fix-001)`), as `git log`
  shows. The tags are the finding numbers of `reviews/2026-11-23-codebase-deep-1/README.md` in
  the workspace next to this checkout.
- **A `CHANGELOG.md` entry** under `[Unreleased]`, under the existing heading (`Added`, `Changed`,
  `Fixed`), ending with the same tag and naming the commit that carries the change, in the terms
  the file's preamble sets. A behaviour that is deliberately not the reference's goes under
  `### Reference divergences`; a deviation of the differential harness itself, under
  `### Certification instrument`; a public type that gained members, under `### Compatibility
  decisions`.
- **The golden with its format change**: when a deliberate change moves a golden, the
  regenerated golden is in the same commit, under the rule above.

## Checkout discipline

- Work on a branch in a worktree (`git worktree add ../sag2-rs.worktrees/<name> -b <branch>`),
  never in the integration checkout.
- No push and no history rewrite from a task branch: no rebase, no force, no amended merge.
  Integration is the maintainer's merge of the task branch.
- Nothing generated is committed: `target/` and `report.json` are git-ignored, and
  `vendor/`, if present, is local scratch.
