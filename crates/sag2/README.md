# sag2

The SAG2 retrieval facade: BM25 recall from a SAG2 index plus the search loop
with its judge seam — `rank_dpp` for diversity, `BatchedJudge` for the token
budget, and `search` for the round-trip. No SQLite, tokio or HTTP knowledge
leaks into the orchestration.

```rust
let result = sag2::search(&index, judge, "query", &options)?;
```

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.

The `bm25_only` and `oracle_search` examples open
`golden/indexes/C0.sqlite`, so they need a checkout of that repository (which
ships the golden tree); the published crate does not.
