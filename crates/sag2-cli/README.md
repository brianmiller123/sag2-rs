# sag2-cli

Command line entry points for a SAG2 workspace: `build` (corpus → SQLite FTS5
index), `update` (apply a directory delta to an opt-in incremental index),
`search` (query one index) and `verify` (replay the reference gate fixtures).
Exit codes are `0` success, `2` a gate comparison failure and `3` a usage, open
or build failure.

```sh
cargo install sag2-cli && sag2-cli search --index corpus.sqlite --query "anchor birthplace"
```

For a long-lived index over a directory tree, `build --incremental --input
<sources> --output <index>` writes the contentless layout with a `source_files`
path map and `contentless_delete=1`; `update --index <index> --input <sources>`
then compares each file's `sha256` with that map and re-chunks only the changed
or new documents (deleting vanished ones) in one transaction, recomputing the
statistics and the corpus signature.  An unchanged tree is a no-op that writes
nothing.  Reads of such an index need `--source-dir`.  The mode is opt-in: a
plain `build` still writes the materialised index byte for byte as before, and
an index built with `--walk-policy` or `--skip-invalid` must be rebuilt rather
than updated.  `--incremental` takes its source tree from `--input`; an
explicit `--source-dir` is refused rather than ignored.  `update` reuses the
profile and chunk layout the index's signature records, so the build's
`--chunk-profile` does not have to be repeated.

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.

`sag2-cli verify` ships in this crate, but its inputs do not: it replays the
`sag2-rs` repository's `golden/` directory **and** needs a separate
`SAG-Benchmark` checkout for the reference scripts (`--reference`, default
`../SAG-Benchmark/sag2/scripts`). The default `--golden` path is relative to
the working directory, so run it from the repository root or pass `--golden`.
Installed without those it exits `3`; `build` and `search` are self-contained.
