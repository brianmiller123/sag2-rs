# sag2-core

The text core of the SAG2 search port: a byte-exact reimplementation of the
reference Python tokenizer (`NFKC` → `lower` → jieba 0.42.1 DAG), the D3
chunker, the pyuca 1.2 / UCA 9.0.0 collator, and the `multilingual-v1-*`
analysis profiles. The certified dictionaries and the compact Unicode tables it
needs are vendored in `data/` (see `data/PROVENANCE.md`).

```rust
let tokens = sag2_core::tokenize("SAG2 是一个基于 FTS5 的检索库");
```

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.
