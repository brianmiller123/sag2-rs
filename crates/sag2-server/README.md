# sag2-server

A read-only local HTTP search API over one SAG2 index, with the two modes the
SAG2-Wiki contract names: `fast` (BM25 retrieval only) and `deep` (the judged
SAG2 search loop). Both call the library paths the CLI and the gates use; this
crate adds transport only and re-implements no scoring.

```text
sag2-server --index <path> [--addr <ip:port>] [--source-dir <dir>] [--dict-dir <dir>]
```

`--addr` defaults to `127.0.0.1:8731`; the port is printed when it is chosen by
the caller (`:0` picks a free one). `--source-dir` is the source tree of a
contentless (`source_dir`) index; a materialised index ignores it. `--dict-dir`
is the runtime dictionary a Japanese index records.

### Binary scope: fast-only

The `sag2-server` binary is a **fast-only** server: it installs no judge, and
there is no flag or configuration file that adds a provider.  Every `deep`
request from the binary answers `409 decision_not_configured`, and
`GET /v1/status` reports `"decision_configured": false` and still lists both
modes (`["fast", "deep"]` describes the contract, not what the binary can run).

`deep` is reachable only by embedding the library: build
`sag2_server::Server` from a `ServerConfig` and install a `Judge` through
`Server::with_judge` (`crates/sag2-server/tests/api.rs` does this).
`fast` needs no judge and works from the binary unchanged.

## Endpoints

All responses are `application/json; charset=utf-8`, `cache-control: no-store`,
and the connection closes after one request (HTTP/1.1, no keep-alive).

### `POST /v1/search`

```json
{"query": "anchor birthplace", "mode": "fast", "paths": ["docs"], "exclude": ["**/draft.md"], "limit": 10}
```

| field | required | meaning |
|---|---|---|
| `query` | yes | 1–2000 characters after trimming; empty is `400` |
| `mode` | yes | `"fast"` (BM25) or `"deep"` (judged) |
| `paths` | no | file or directory prefixes inside the index's source tree; only a contentless index has one |
| `exclude` | no | globs over the stored paths (`*` does not cross `/`, `**` does) |
| `limit` | no | `1..=100`, default `10` |

Unknown fields, wrong types and out-of-range values are `400 invalid_request`.
A path/exclude filter against a materialised index is `400 invalid_request`
(the index stores no path map). `deep` without a configured judge is `409
decision_not_configured`.

The success body is:

```json
{"request_id": "1", "mode": "fast", "elapsed_ms": 0, "results": [
  {"document_id": 1, "title": "Anchor", "score": -1.2, "path": "docs/a.md",
   "sha256": "…", "start_char": 0, "end_char": 37}
], "truncated": false}
```

`results` holds the top `limit` hits in the mode's own order. `score` is the
mode's ranking score: BM25 for `fast`, the judge's `noul` score for `deep`.
`path`/`sha256` come from `source_files` and are `null` on a materialised
index; `start_char`/`end_char` are the first span's start and the last span's
end (code points). Floats use CPython's `repr` text, like the CLI's `--json`.
The server asks retrieval (and the judge loop) for one candidate beyond `limit`
so `truncated` can report that more candidates exist.

### `GET /v1/status`

```json
{"request_id": "2", "index": "/abs/index.sqlite", "profile": "sag2-zh-v1",
 "documents": 4, "chunks": 6, "modes": ["fast", "deep"], "decision_configured": false}
```

### `GET /v1/folders`

```json
{"request_id": "3", "folders": ["docs", "guides"]}
```

Distinct top-level folders of the stored source paths, ascending. A
materialised index has no source map and answers `[]`.

## Assumptions and limits

- **No authentication and no TLS.** The API is meant to be bound to a
  loopback address (`127.0.0.1`/`::1`) on a single-user machine. A caller that
  binds a routable address exposes the index to every peer that can reach it;
  the server has no credentials, origin check or rate limit.
- One thread per connection, capped at 64 concurrent connections (`503
  server_busy` beyond that). Reads and writes time out after 10 seconds.
- Request head at most 16 KiB (`431`), body at most 64 KiB (`413`). Query,
  limit and candidate work are bounded per request as above.
- The index handle is opened read-only and shared by every connection; the
  reader pool is already concurrency-safe. No endpoint writes the index or any
  file.
