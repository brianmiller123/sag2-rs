# sag2-cli

Command line entry points for a SAG2 workspace: `build` (corpus → SQLite FTS5
index), `search` (query one index) and `verify` (replay the reference gate
fixtures). Exit codes are `0` success, `2` a gate comparison failure and `3` a
usage, open or build failure.

```sh
cargo install sag2-cli && sag2-cli search --index corpus.sqlite --query "anchor birthplace"
```

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.

`verify` replays the repository's `golden/` fixtures and, by default, the
reference checkout at `../SAG-Benchmark/sag2/scripts`; both need a checkout of
that repository, not the published crate. `build` and `search` are self-contained.
