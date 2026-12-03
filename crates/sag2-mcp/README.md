# sag2-mcp

A read-only [MCP](https://modelcontextprotocol.io/) server over one SAG2 index.
It speaks JSON-RPC 2.0 as newline-delimited messages on stdin/stdout, keeps no
port open, and exposes four tools:

| tool | what it does |
|---|---|
| `sag2_search` | BM25 retrieval shaped one result per file (`S4-6`), with `locations` in the code-point coordinates `sag2_read` accepts |
| `sag2_read` | one page of an indexed source file, sha256-verified against the index |
| `sag2_grep` | literal text across the indexed files, with context lines and `-w`/`-x` semantics |
| `sag2_list` | the indexed files under a path, in stable path-depth-first order |

Every tool is annotated read-only (`readOnlyHint: true`,
`destructiveHint: false`); the server has no write, move or delete path.  The
file set is the index's `source_files` map, so a file the index does not contain
is never surfaced, and a `path` argument can only narrow a request.

## Run

```sh
cargo run -p sag2-mcp -- \
    --index corpus.sqlite --source-dir corpus/
```

`--source-dir` is required for a contentless index (`sag2-cli build
--source-dir`); a materialised index ignores it.  `--dict-dir` (or
`SAG2_DICT_DIR`) resolves a Japanese index's runtime dictionary.  Diagnostics go
to stderr, never to the protocol stream, via `SAG2_LOG`.

## Protocol surface

- `initialize` (with the MCP protocol version handshake) and the
  `notifications/initialized` notification.
- `ping`.
- `tools/list`.
- `tools/call` for the four tools above; a tool failure is returned as a
  result with `isError: true`, an unknown tool is JSON-RPC `-32602`, and an
  unknown method is `-32601`.
