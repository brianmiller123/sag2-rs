# sag2-index

Reads, builds and queries the SQLite FTS5 index a SAG2 corpus lives in: the
signature/open decision table, the cached seven-key statistics, retrieval with
pruning and the `Lexical` / `Phrase3` match expressions. This is the only crate
in the workspace that depends on `rusqlite`, so the `sqlite3` link constraint
lives in one place.

```rust
let (index, outcome) = sag2_index::CorpusIndex::open(path, &corpus, &fingerprint, options)?;
```

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.
