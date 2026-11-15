# sag2-cli

Command line entry points for a SAG2 workspace: `build` (corpus → SQLite FTS5
index), `search` (query one index) and `verify` (replay the reference gate
fixtures). Exit codes are `0` success, `2` a gate comparison failure and `3` a
usage, open or build failure.

```sh
cargo install sag2-cli && sag2-cli search --index corpus.sqlite --query "anchor birthplace"
```

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.

`sag2-cli verify` ships in this crate, but its inputs do not: it replays the
`sag2-rs` repository's `golden/` directory **and** needs a separate
`SAG-Benchmark` checkout for the reference scripts (`--reference`, default
`../SAG-Benchmark/sag2/scripts`). The default `--golden` path is relative to
the working directory, so run it from the repository root or pass `--golden`.
Installed without those it exits `3`; `build` and `search` are self-contained.
