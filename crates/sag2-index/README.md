# sag2-index

Reads, builds and queries the SQLite FTS5 index a SAG2 corpus lives in: the
signature/open decision table, the cached seven-key statistics, retrieval with
pruning and the `Lexical` / `Phrase3` match expressions. The schema, the
`Connection` lifetime and the retrieval SQL live here; `sag2-cli` and
`sag2-linktest` depend on `rusqlite` too, and all three build the same
`bundled` SQLite amalgamation (one `libsqlite3-sys` in the graph).

```rust
let (index, outcome) = sag2_index::CorpusIndex::open(path, &corpus, &fingerprint, options)?;
```

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.
