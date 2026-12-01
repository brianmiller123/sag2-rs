# AGENTS.md

Entry point for an agent session in this repository — the Rust port of the SAG2 retrieval core.
The rules a human contributor also needs (toolchains, setup, the golden refresh, the `#[ignore]`
convention, the supply chain, what a pull request must show, the checkout discipline) are stated
once in [`CONTRIBUTING.md`](CONTRIBUTING.md): this file states the certification contract,
collects the exact commands, and adds what only an agent session has to know.

- Design authority: `../SAG2-Rust-移植设计.md`.
- Record of API-visible changes: [`CHANGELOG.md`](CHANGELOG.md).
- The reference implementation: `../SAG-Benchmark`, read-only, at the commit
  `golden/manifest.json` records (`.reference.commit`).

## The certification contract

Gates A–D byte-certify the default pipeline against the Python reference on the committed
`golden/` fixtures. Three consequences bind every change, an agent's as much as a human's:

- **A change that moves the default ranking's bytes is a defect**, not a golden to refresh. Fix
  the code; a golden moves only under
  [the golden refresh rule](CONTRIBUTING.md#the-golden-refresh-rule).
- **Never weaken a gate to make it green**: no hand-edited reference dump, no relaxed selector,
  no "print only" in place of an assertion (`tools/differential/README.md`, "Refresh protocol";
  `crates/sag2-bench/README.md`, "CI determinism gate").
- **Never write to the reference checkout.** Any other revision of it is a different contract.

An agent session does not decide that a byte-moving change is intended. It records the
divergence it observes, with the command and the output that show it, and leaves the decision
to the maintainer.

## Commands

The rules behind them are in [`CONTRIBUTING.md`](CONTRIBUTING.md); these are the commands, from
the repository root, with the reference checkout at `../SAG-Benchmark` (the sibling path
`verify` reads by default — pass `--reference <path>` when it lives elsewhere):

```sh
cargo +1.100.0 fmt --all --check
cargo +1.100.0 clippy --workspace --all-targets --locked -- -D warnings
cargo +1.100.0 test --workspace --locked
cargo +1.88 build --workspace --locked                                  # the MSRV
cargo +1.100.0 run --locked -p sag2-cli -- verify --gate A --golden golden/
cargo +1.100.0 run --locked -p sag2-cli -- verify --gate B \
    --fixtures sortkeys,expansion --golden golden/
cargo +1.100.0 run --locked -p sag2-cli -- verify --gate C \
    --fixtures search,journal --golden golden/
cargo +1.100.0 run --locked -p sag2-cli -- verify --gate D \
    --fixtures tokenizer,chunks,index --golden golden/
```

`verify` exits `0` when every case matches, `2` on a comparison failure and `3` when the golden
cannot be trusted; run it from the repository root, because `--golden` is relative to the
working directory. [CONTRIBUTING.md](CONTRIBUTING.md#the-gates) has the rest of the matrix —
the feature builds, the lindera targets, the Python suites, the supply-chain commands.

Verify a change with the suites and gates it touches, and keep each command's output with its
exit status as evidence; the repository's full matrix is the workflow's job, not a prerequisite
for a pull request ([what a pull request must show](CONTRIBUTING.md#what-a-pull-request-must-show)).

## Rules by topic

Each lives in `CONTRIBUTING.md`; none is restated here.

- [Toolchains](CONTRIBUTING.md#toolchains) — the toolchain of every command and the MSRV
  floor.
- [Setup](CONTRIBUTING.md#setup) — the sibling reference checkout and the revision it must be at.
- [The `#[ignore]` convention](CONTRIBUTING.md#the-ignore-convention) — which tests do not run by
  default, why, and how to run them.
- [The golden refresh rule](CONTRIBUTING.md#the-golden-refresh-rule) — when a golden moves and who
  moves it.
- [Supply chain](CONTRIBUTING.md#supply-chain) — what a dependency change must carry.
- [Checkout discipline](CONTRIBUTING.md#checkout-discipline) — where work happens and what is
  never done to a branch.

## Checkout discipline for an agent session

The [checkout discipline](CONTRIBUTING.md#checkout-discipline) is the same for an agent; a
session adds two checks of its own. Before the first write, confirm the checkout with
`git rev-parse --show-toplevel` and never fall back to the integration checkout. Commit with the
configured identity — `git config user.name` and `user.email` are set; never override them and
never synthesize one.

## Records outside the repository

The plans, the task briefs, the reports and the reviews are not in this checkout. They live in
the workspace next to it:

- `../plans/<plan-id>.md` — a plan; `../plans/sdd/<plan-id>/` — that plan's task briefs
  (`task-N-brief.md`), reports (`task-N-report.md`), reviews (`task-N-review.md`), the progress
  ledger (`progress.md`) and the evidence logs (`evidence/`).
- `../reviews/` — audit reports and review bundles; the finding numbers of the `(#fix-NNN)` tags
  are those of `../reviews/2026-11-23-codebase-deep-1/README.md`.
- `../SAG2-Rust-移植设计.md` — the design document.

A report is a source of facts about a change, not a source of wording: before a claim from a
report is written into this repository's records, check it against the checkout at hand.

## What an agent writes here

- Code, tests and the records the task names; nothing else. A finding outside the task's files
  goes into the task report, not into an unrequested edit.
- The records the pull-request rules name — the `CHANGELOG.md` entry, the tags on the commit
  subject — as [that section](CONTRIBUTING.md#what-a-pull-request-must-show) defines them.
- Commit messages that say what the commit does; the body, when one is needed, carries the why.
