# sag2-json

The byte-exact CPython 3.12 JSON codec the SAG2 port needs for its
outward-facing payloads: insertion-ordered objects, `float.__repr__` bytes for
numbers, `ensure_ascii=False` UTF-8 passthrough, and CPython's `NaN` /
`Infinity` spellings. `serde_json` is not used, because the payload bytes are
part of the request cache key.

```rust
let body = sag2_json::compact_json(&value);
```

Part of <https://github.com/brianmiller123/sag2-rs>. MIT licensed.
