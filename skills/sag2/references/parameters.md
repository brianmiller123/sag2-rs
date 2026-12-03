# sag2-cli parameters

The identifiers below are the ones the commands' help text prints for the
version in use; check the local build's help before automating a flag.
`--output` and `--index` name a file; a directory is reported as `is a
directory` instead of SQLite's opaque `disk I/O error`.

## build

| Parameter | Meaning |
| --- | --- |
| `--input` | JSONL file, or a directory of UTF-8 files (required). |
| `--output` | The index file to write (required). |
| `--profile` | `sag2-zh-v1` (default) or `multilingual-v1-<lang>`; recorded in the index. |
| `--dict-dir` | Dictionary directory for a Japanese index; other profiles refuse it. |
| `--chunk-chars` | Chunk target in characters; at least 2. |
| `--index-workers` | Build workers; throughput only, never the inserted rows. |
| `--force` | Add the SAG2 tables to an existing non-SAG2 SQLite database. |
| `--walk-policy` | Opt-in directory selector: skip dot-directories, keep only known Markdown/text/code/config extensions, apply `.gitignore`/`.sagignore`; an unreadable or malformed rule file fails the build. Refused for a JSONL input. |

A directory build is fingerprinted over the sorted relative-path list, so its
signature changes exactly when the corpus does.

## search

| Parameter | Meaning |
| --- | --- |
| `--index` | The index file to query (required). |
| `--query` | The query text (required); one complete question. |
| `--query-mode` | `lexical` (default, byte-certified) or `phrase3` (opt-in, query-side only). |
| `--judge` | `oracle` runs the full SAG2 loop with the deterministic fixture judge; omit for BM25 retrieval only. |
| `--limit` | Candidates retrieved and printed; default 10, at most SQLite's signed 64-bit range. |
| `--dict-dir` | Dictionary directory for a Japanese index; other profiles refuse it. |
| `--source-dir` | Source tree of a contentless index; a materialised index ignores it. |
| `--json` | Emit one compact JSON report (`mode`, `limit`, `hits`) instead of text rows; floats use CPython `repr`. |

The index is opened as the profile it records, and the query is tokenised by
that same pipeline. Nothing in `search` writes to the index.

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Success. |
| `2` | A gate comparison failed (`verify` only). |
| `3` | A usage, build or open failure; the message is the typed error, never a panic. |

## Environment

| Variable | Meaning |
| --- | --- |
| `SAG2_DICT_DIR` | Ambient dictionary directory; consulted only for a profile that segments with a dictionary. |
| `SAG2_LOG` | Log level for the run: `off`, `error`, `warn`, `info`, `debug` or `trace`; unset or misspelt means `warn`. |

An explicit `--dict-dir` passed to a dictionary-free profile is refused with
`AnalysisError::DictionaryUnused`; `SAG2_DICT_DIR` is consulted only for a
profile that segments with a dictionary and is ignored otherwise.
