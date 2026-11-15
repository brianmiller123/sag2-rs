# sag2-rank-sys

Bindings for the vendored `sag_rank.c` FTS5 scoring functions. The C file is
compiled into a static archive and linked into the process, which replaces the
reference implementation's runtime `load_extension` with a statically linked
`sqlite3_create_function` registration — `sag_stats` caches the per-query
statistics blob, and `sag_bm25` ranks from it.

```rust
unsafe { sag2_rank_sys::register(db)? };
```

This crate deliberately has no SQLite dependency: the amalgamation belongs to
`sag2-index` through `rusqlite`'s `bundled` feature.

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.
