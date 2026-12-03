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
| `--chunk-profile` | Opt-in chunking: comma-separated `tables`, `formulas`, `bounded`, `resources`, or the aliases `structured` (tables+formulas) and `all`; empty/absent is the certified default. A non-default profile is signed in `chunk_policy` (`+tables`, …). An unknown value is a usage failure. |
| `--source-dir` | Build a contentless index against this existing source tree: each row's `path` is read from it and `source_files` stores path/sha256 instead of chunk text. Requires a `path` on every JSONL row. Omit for a materialised index. |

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
| `--path` | Restrict retrieval to a stored file or directory prefix (repeatable); needs a contentless index. |
| `--exclude` | Drop stored paths matching a glob (repeatable, `*` does not cross `/`, `**` does); needs a contentless index. |
| `--with-line-columns` | Append the derived 1-based `line:column` of each hit's first span as a fifth tab-separated field; with `--json` add `line` and `column` to each hit. |
| `--json` | Emit one compact JSON report instead of text rows; floats use CPython `repr`. The report keys are `index`, `profile`, `mode`, `judge`, `limit` and `hits`; each hit has `document_id`, `title`, `score`, `jev_score`, `fusion_score`, `path`, `start_char`, `end_char` and `sha256`, plus `line` and `column` with `--with-line-columns`. |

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
