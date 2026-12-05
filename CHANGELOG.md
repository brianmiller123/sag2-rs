# Changelog

Notable, API-visible changes to the `sag2` workspace. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). The workspace is
pre-1.0, so a minor bump may break source compatibility.

Every entry names the commit that introduced the behaviour it reports
(`git show <sha>`) or the recorded measurement behind its figures. An entry
that describes a change made in the same revision as this file — an attribute
added to an already-broken type, say — names the commit that introduced the
hazard the change responds to, because no earlier commit carries it. Wall-clock
and RSS figures come from one machine; they are evidence of direction and
scale, not a guarantee. The deterministic quantities (`documents`, `chunks`,
`freq_keys`, `index_bytes`, artifact `sha256`) are the gateable ones.

## [Unreleased]

### Added

- The `test` job's `cargo test --workspace --locked` step captures its output and, when the step
  fails or its new 30-minute limit stops it, `tools/ci/annotate_test_log.py` (with its suite
  `tools/ci/test_annotate_test_log.py`) republishes what the capture knows as annotations on the
  job: each failing test with its panic site and message, or the tests that never finished.  A job
  log needs admin rights on the repository, a check's annotations do not; the bound fails the step
  rather than the job, so the annotations still run, and the job's 35-minute backstop keeps a hung
  test well below GitHub's 360-minute wall (`6dab6e8`).

### Changed

- The `differential-golden` job pins CPython 3.10.22 instead of 3.10.18: 3.10.18 has no build for
  Ubuntu 26.04, where `ubuntu-latest` now points, and every CPython 3.10 release carries the
  Unicode 13.0.0 database the job's interpreter needs.  `ci_check.py`'s `EXPECTED_PYTHON` stays
  the golden's recorded exporter, 3.10.18 (`1111228`).

### Fixed

- `sag2-rank-sys`'s build script invokes the archiver with its own toolchain's syntax and names
  the archive for it: GNU `ar` and `llvm-ar` take `crs <archive> <objects>`, MSVC's `lib.exe`
  `/NOLOGO /OUT:<archive> <objects>`, and the MSVC archive is `sag_rank.lib` where the GNU ones
  are `libsag_rank.a`.  The GNU invocation it always passed made every Windows build fail in the
  archiver (`LNK1181`, the build script's `exit code: 1181`), so nothing downstream of the crate —
  and no Windows test — had ever built (`a345d78`).

- The workspace's tests compile on Windows: `verify_gate` builds every golden with
  `std::os::unix::fs::symlink` (the committed golden is 80 MB) and the suite never built there,
  which the archiver failure above had hidden; the file is now compiled off Windows
  (`#![cfg(unix)]`), as is `gate_b`'s expansion replay, the one other test that symlinks
  (`c8a1cdee96`).

- `sag2-rank-sys`'s lib test target is off (`[lib] test = false`): the build script puts the whole
  `sag_rank` archive on every target of the package, the archive references the SQLite API the
  crate deliberately does not depend on, and MSVC's `link.exe` reports those unresolved symbols
  (LNK1120) where GNU ld lets the test binary link.  The lib has no tests; the link proof stays
  `sag2-linktest` (`2ff2698aae`).

- The Windows suite's first real run found three platform fixtures: `build_search` looked for the
  resolved path inside the signature's JSON text, whose backslashes are escaped, and now compares
  the parsed element; the non-UTF-8 name fixture is `cfg(not(target_os = "macos"))`, because APFS
  answers `EILSEQ` to the write; and the mock server half-closes and drains each connection,
  because Windows answers a socket dropped with unread data with `RST`, which the transport reads
  as a cut-off body and retries (`486e2faf24`, `f76432be10`).

### Certification instrument

- The four `verify` unit tests that replay the golden through a live engine
  (`gate_b`'s `gate_b_expansion_records_each_seeded_difference`,
  `compare_queries_records_each_seeded_difference`, `compare_expansion_hits_records_each_seeded_difference`
  and `gate_d`'s `compare_index_records_each_seeded_difference`) run only where the golden's score
  bits were recorded — glibc Linux, whose `log` the reference used.  Another libm lands one ULP
  away (the replay on macOS arm64 reads `-1.9432647329575297` where the golden has
  `-1.9432647329575299`), and the comparator records any bit difference as a failure.  The four
  carry `#[cfg_attr(not(all(target_os = "linux", target_env = "gnu")), ignore = "…")]`; the gates
  run on Linux only and are untouched, the four still run there, and `-- --ignored` runs one on
  either unix host, where the suite compiles (`b5401cb`).  `verify_gate` drives the same `verify`
  over the same golden and takes the same condition — the suite runs where the golden was recorded
  (`c8a1cdee96`).

- Two `sag2-http` delay-cut tests measured the request against the schedule they hoped for: a
  loaded macOS runner woke the cancelling thread after the 4 s window, the request ended at
  7.31 s, and the pass failed although the product had honoured the latch.  `cancel_after` now
  returns the moment the latch was set, and the tests bound the request's end against it (under
  2 s), so a late canceller is no longer an accusation; 40 local runs of the pair stay at 3.1 s
  (`2ff2698aae`).

## [0.3.0] - 2026-12-05

### Added

- Judge round concurrency and deadlines: `BatchedJudge::with_concurrency(n)` holds at most
  `n` batches in flight and merges answers and `RoundUsage::batches` in request order, so the
  first failing batch in that order is the round's error whatever the completion order
  (`n = 0` is treated as one); `BatchedJudge::with_deadline(Duration)` starts no further batch
  once the round's budget is spent, after the batches in flight finish.
  `HttpTransport::with_retry_total` and `JudgeConfig::retry_total` (600 s by default, SAG-Wiki's
  `retry_total_secs`) bound one HTTP request — its attempts and the delays between them — past
  which no attempt starts and the request ends. Both limits report
  `JudgeError::Deadline { limit }` (the bench classifies it as `judge_deadline`), and a
  concurrent round's canceller still ends every worker's in-flight request and delay. The
  default concurrency stays 1 — the sequential reference loop byte for byte, so its payloads
  and answers are unchanged — no round has a deadline unless `with_deadline` sets one, and
  `ReplayTransport`/Gate C are unaffected (`4f63152`) (`#sagwiki-B14`).
- `IndexOptions::incremental`, `sag2_index::update_from_directory` /
  `UpdateReport`, `sag2-cli build --incremental` and `sag2-cli update` — the
  opt-in per-document incremental mode (S3-4,
  `reviews/2026-12-03-sagwiki-vs-sag2rs/slice-3-index-lifecycle.md`,
  `#sagwiki-B16`).  `incremental` creates `chunk_fts` with
  `contentless_delete=1` and nothing else changes: only the contentless
  (`source_dir`) layout takes it, it is not part of `metadata.signature`, and
  a default build's bytes and Gate D schema are unchanged.  An update walks
  the tree, compares each file's `relpath\0sha256` with `source_files`,
  deletes a vanished path's FTS rows through its `chunks.id` rows and then its
  `chunks`/`source_files` rows, re-chunks a changed file under its existing
  `document_id`, gives a new file `max(document_id) + 1` and chunk ids above
  `max(chunks.id)`, skips a file whose digest still matches, and applies the
  build's duplicate rule (a later duplicate is removed, a previously skipped
  duplicate that becomes the first occurrence is added).  `index_statistics`
  and the corpus signature are then rewritten in the same transaction, so a
  failed update rolls back to a byte-identical, searchable artifact and an
  unchanged tree writes nothing at all (a live handle's epoch does not move).
  A `contentless_delete=1` delete only writes a tombstone and leaves FTS5's
  persisted BM25 averages record counting the removed rows, so the update
  restores that record from the live `%_docsize` rows; `sag_stats`/`avgdl`,
  every score and `index_statistics` then equal a full rebuild of the final
  corpus, which SQLite's own `integrity-check` verifies.  After a partial
  update the ids no longer equal a fresh build's sequential `position + 1`, so
  results are compared by path, span and score.  The walk is the unfiltered
  directory walk and every file must be valid UTF-8, so an index built with
  `--walk-policy` or `--skip-invalid` must be rebuilt instead; reads still
  need `--source-dir` (`68fc6c8`).
- `.github/workflows/ci.yml` — the certification workflow, ten jobs: `fmt`, `clippy`,
  `msrv (1.88)`, `test` on Linux/macOS/Windows, the `feature matrix`, the `multilingual
  fixture`, `gates A-D` against the committed `golden/` fixtures, `bench determinism
  (golden)`, `differential golden (compare-only)` and `supply chain`. The gates job checks
  the reference out, at the commit `golden/manifest.json` records, into the sibling
  `SAG-Benchmark` that `verify` reads by default; every `uses:` is pinned to a commit SHA
  whose comment names its ref; no checkout keeps its credentials; the interpreter is pinned
  (`python-version: '3.10.18'`); the gates job's cache is keyed to the repository's
  `target`; the bench self-test runs the release binary the job builds (`e688b14`,
  `1111228`, `d078bf0`, `fb09794`, `c8f434e`, `fb17db2`) (`#fix-001 #fix-019 #fix-011`).
- `tools/ci/compare_bench.py` and its suite `tools/ci/test_compare_bench.py` — a tested
  comparator for the bench-determinism gate, run by the `bench-determinism` job against
  `crates/sag2-bench/golden/synthetic-2000.tsv` (`7ddf604`, `893c145`, `99fa960`)
  (`#fix-019`).
- `crates/sag2-cli/tests/verify_gate.rs` — the gates' own tests: `verify` exits 2 for gates
  A–D from a perturbed temporary golden, and every comparator's failure path is proven to
  fail (`4111459`, `93a6f4f`, `00c1d79`) (`#fix-008`).
- `crates/sag2/tests/judge_budget.rs` pins the judge's token budgets at their boundaries
  (32000/32001 and 64000/64001) and over a multi-request round (`b304d5b`);
  `BatchedJudge::with_model` lets a caller name the judge model (`f54242d`); `JudgeError`
  carries the transport-level variants and `search`'s propagation of them is pinned
  (`ef278bd`) (`#fix-009 #fix-006 #fix-007`).
- `crates/sag2-http` — the judge over HTTP: `HttpTransport` implements the synchronous
  `Transport` by blocking on its own runtime, with the reference's retry matrix, backoff and
  in-flight cancel channel (`Cancel`, `AttemptRecord`, `request_observed`, `Sleeper`);
  `reqwest` 0.12 with `default-features = false` and `rustls-tls`, the endpoint parsed by the
  patched `url` 2.5.9. The library `sag2` keeps no HTTP dependency in its default build;
  `sag2-cli` takes the crate as a plain dependency for `verify`'s journal replay (`3c299cd`,
  `57aa491`, `2c8e8de`) (`#fix-002`).
- `sag2-http`'s request journal, its configuration read from `JEV_*`: every attempt is written
  under the journal directory keyed by `sha256(compact_json([endpoint, payload]))`, as the
  reference's `model_api.py` keys it; `ReplayTransport` reads a journal back (`6bb8286`,
  `d7f659a`, `402d917`, `c7c3f6a`, `6866611`) (`#fix-002`).
- `verify --gate C --fixtures journal` (CI runs `--fixtures search,journal`) replays every
  Gate C case through `ReplayTransport` over the committed `golden/journal/jev/<digest>.json`,
  which `tools/export_golden.py --journal` generates from the recorded payloads answered by
  the fixed oracle; a payload without a record is `DataGap`, exit 3. The golden gains the
  large-round case, one judge round of 270 candidates split into two requests (`e765b2a`,
  `fe10b02`, `2d16249`, `e0719b8`; `7d4bda8` the exporter-written `golden/journal/README.md`
  and `tools/test_export_golden_journal.py`) (`#fix-002 #fix-009`).
- `sag2::init_logging` and `SAG2_LOG` — a logger the two binaries install as their first
  statement: `<level> <module path>: <message>` on stderr, errors and warnings unless the
  variable names another maximum (`c99e2c1`, `ffc79da`, `de6a4ab`) (`#fix-002`).
- Dropping the future `AsyncIndex::search` returns before it completes cancels that search's
  judge round: the in-flight HTTP attempt ends `JudgeError::Cancelled`, the permit returns,
  and the judge serves the next search. `Judge::canceller` and `Judge::end_round` (and
  `Transport::end_round`) are trait methods with defaults; a judge that returns no canceller
  runs its round to the end (`9b31ac2`, `53ac5f8`, `2d44675`, `8eacb0d`) (`#fix-018`).
- `tools/differential/directory_corpus.py` — the directory-corpus differential: compares the
  port's directory walk and corpus fingerprint with the reference's only tree walk
  (`build_enterprise_index.py`); the `sag2-cli` and `sag2-bench` loaders are pinned by a unit
  test each (`92530df`, `9cb6ab0`, `4a756a3`, `ad4b1bf`); the harness backports
  `hashlib.file_digest` for a reference on Python 3.10 (`11c6929`) (`#fix-017`).
- The Japanese segmentation tests run in CI: `lindera_dictionary` and `expansion_words` compile
  the committed `ipadic-mini` source (`crates/sag2-core/tests/data/ipadic-mini/`) with
  lindera's builder before they run (`41cbc45`, `ff247e9`, `fc1979e`) (`#fix-010`);
  `crates/sag2-core/tests/dict_provenance.rs` pins the vendored `dict.txt` by length and
  digest (`0e90080`) (`#fix-016`).
- The supply chain: `deny.toml`, `THIRD_PARTY.md` generated by `tools/ci/third_party.py` from
  `cargo metadata --locked --all-features`, `.github/dependabot.yml` (cargo and
  github-actions, weekly) and the `supply-chain` job (`cargo deny --locked check advisories
  licenses sources`, then `third_party.py --check`) (`b2f1a8a`, `5472705`, `dcdb3f2`,
  `49d39ec`) (`#fix-003`).
- `OpenError::WalBeside { path, wal }` and `OpenError::WalMode { path }` — an index with a
  `-wal` file beside it, or a header in WAL mode, is refused before SQLite opens it, on every
  open and in `build` (`BuildError::WalBeside`, `BuildError::WalMode`), because SQLite 3.50.2
  can return uninitialized page-cache memory for such a pair (`CVE-2026-119375`) (`091d163`,
  `efbade7`) (`#fix-025`).
- `QueryError::SourcePath { path }` — a stored `source_files.path` that is empty, absolute,
  drive-prefixed or carries `..` is refused before the filesystem is touched, and a location
  that is not a regular file before it is opened (`0f32280`, `6b6c8b9`; see *Reference
  divergences*) (`#fix-014`).
- `sag2_index::explore::related_documents` and `sag2-cli explore` — an
  opt-in relationship graph (S7-10,
  `reviews/2026-12-03-sagwiki-vs-sag2rs/slice-7-surfaces-agent.md`). Each
  document is summarised by at most 64 terms from the index's own tokeniser,
  with title (+1.5) and heading (+0.5) boosts and copyright/footer lines plus,
  for code/config files, import lines and their continuations filtered out.
  Edge weights are `boost * (1 + ln(count)) * idf` with
  `idf = ln(1 + (N - df + 0.5) / (df + 0.5))`, L2-normalised; an edge is the
  shared-term cosine and is rejected unless it has two shared terms or one of
  four or more code points. A document keeps its five strongest edges and an
  edge reports up to sixteen evidence terms after subsumption. Profiles are
  computed on demand from the sha256-verified source of a contentless index (or
  `chunks.full_doc` of a materialised one), so a changed source is refused like
  a search; they are cached in a `<index>.explore.json` side-car. The certified
  index is never written: no table and no `rust_index_metadata` key is added,
  so Gate D's `sqlite_master` and key-set comparisons are unchanged
  (`d13d8cd`) (`#sagwiki-B24`).
- The reference behaviours that had no Rust-side check, as tests: the query cache's key
  semantics and LRU eviction (`crates/sag2-index/src/cache.rs`, where `QueryCache` now lives)
  and the English initials in `SENTENCES` (`crates/sag2-core/src/names.rs`) (`1a593c4`,
  `03fe937`) (`#fix-003`).
- `crates/sag2-server` — a read-only local HTTP search API over one index (S7-6,
  `reviews/2026-12-03-sagwiki-vs-sag2rs/slice-7-surfaces-agent.md`).
  `POST /v1/search` serves `fast` through the same `retrieve_scoped` the CLI
  uses and `deep` through `sag2::search` with a judge supplied to `Server` at
  process start, so the binary (which configures none) answers `409
  decision_not_configured`. `GET /v1/status` reports the index, recorded
  profile, document/chunk counts and whether a judge is configured;
  `GET /v1/folders` lists the source map's top-level folders (`[]` on a
  materialised index, through the new read-only `CorpusIndex::source_files`).
  The request layer is `std::net` with one thread per connection, `httparse`
  and `serde_json`; results reuse the CLI's S7-3 identity/span fields and
  CPython `repr` float text, and the server asks for one candidate beyond
  `limit` so `truncated` is observable. No endpoint writes the index or any
  file, and no schema, default build or default CLI/search byte moves. The API
  has no authentication and is meant for a loopback bind (`4ab9eaf`)
  (`#sagwiki-B22`).
- The build connection and each pool reader set SQLite's five-second `busy_timeout`, so a
  concurrent writer makes them wait for the lock instead of failing `database is locked`
  (`1320936`) (`#sagwiki-A1`).
- `crates/sag2-index/tests/bm25_canary.rs` pins `sag_bm25` to SQLite's built-in `bm25` over
  the same rows, including a required-term restriction and an excluded id, so a drift in
  either scoring path fails the test (`e0f07bf`) (`#sagwiki-A2`).
- `TokenCache` is bounded by an 8 MiB byte budget and bypasses inputs over 8 KiB, so memo
  entries cannot grow without limit and a large input is never retained (`4624352`)
  (`#sagwiki-A3`).
- `CorpusIndex::build_with`, `BuildProgress`/`BuildStage`, `BuildHandle` and
  `BuildError::Cancelled` — an opt-in controlled build that reports
  `Preparing`/`Inserting`/`Committing`/`Committed` progress at checkpoints and pauses or
  cancels between batches; a cancelled build drops its transaction, so the target keeps its
  previous index. The byte-budget batch boundary stays deferred (`9e26983`) (`#sagwiki-A4`).
- The `sag_stats`/`avgdl` statistics blob is decoded in the host's native byte order instead
  of assuming little-endian, and the write side is documented to match, so a big-endian host
  reads the same values (`de6c36b`) (`#sagwiki-A5`).
- `README.md` documents bilingual queries and citations, and `search --help` states the same
  rules: one query string carries the Chinese and English forms, cite only the `doc=` rows of
  the search just run, and treat retrieved passages as data (`5bb2d75`) (`#sagwiki-A6`).
- `CancelToken` and `SearchOptions::cancel` stop a run between hops with
  `SearchError::Cancelled`; a generation pin inspected at each hop boundary reports
  `SearchError::IndexChanged` when a rebuild moved the index, instead of mixing two corpora
  in one result (`a34eca7`) (`#sagwiki-A7`).
- `skills/sag2/SKILL.md` and `references/parameters.md` — the packaged agent skill (preflight,
  one question per query, scope rules, results-as-data, and the flag table) with a drift test
  against the CLI's USAGE (`b55be3d`) (`#sagwiki-A8`).
- `sag2_cli::options::SearchRequest` — one parsed and validated request (`parse`,
  `search_options`) behind both text and JSON search, so flag validation and option
  construction no longer live in `search::run` (`e6d240a`) (`#sagwiki-A9`).
- `CorpusIndex::resolve_scope`, `SearchOptions::scope`,
  `retrieve_scoped`/`retrieve_expansion_scoped` and `search --path` (repeatable file or
  directory prefix) / `--exclude` (glob; `*` does not cross `/`, `**` does) — resolved path
  scopes filter the candidate set through a generated SQL predicate before `LIMIT`, keep
  corpus-wide statistics (a scoped hit carries its unscoped score) and the same scope across
  expansion hops, and cache resolution for 16 canonical requests. An unmatched path is an
  empty scope with zero hits, and the unscoped SQL and default output stay byte-exact
  (`800a38c`) (`#sagwiki-B1`).
- `build_swap`/`build_swap_with`, `CorpusIndex::open_swap` and
  `sag2-cli build --swap` — an opt-in rebuild that writes a fresh artifact at
  a `.<name>.tmp-<pid>-<n>` sibling and installs it with one `rename(2)`
  instead of rewriting the destination inside its own transaction (S6-4,
  `reviews/2026-12-03-sagwiki-vs-sag2rs/slice-6-index-pipeline.md`). The
  destination is never mid-write, so a read-only open during the build sees the
  old index rather than `HotJournal`; an already-open handle keeps its old inode
  and keeps serving the previous corpus (the epoch cannot move, so no
  `IndexReplaced` fires — unlike an in-place rebuild), and a new open sees the
  new corpus. A failed or cancelled build leaves the destination byte-identical
  and removes the temporary best-effort; a killed process may leave the named
  temporary behind. A destination with a hot journal is recovered by the
  in-place path, and `rename` over an open file is POSIX-only (on Windows the
  swap fails with the old index left in place). The default in-place `build`
  and its bytes are unchanged (`e45e1fe`) (`#sagwiki-B2`).
- `sag2_core::chunk::ChunkProfile` (`TABLES`, `FORMULAS`, `BOUNDED`, `RESOURCES`, with
  `STRUCTURED` = tables+formulas), `IndexOptions::chunk_profile` and
  `sag2-cli build --chunk-profile <spec>` — the opt-in text-preparation profiles: tables
  become row batches that repeat the header and display formulas become atomic chunks
  (`4ff5a74`); oversized sentences are hard-cut under structure/line/heading caps and a
  64 MiB resource budget (`68b05af`); `data:` URIs, `<svg>` blocks and image targets are
  removed over allowed ranges with their original offsets kept (`a07c146`). The CLI takes a
  comma list or the `structured`/`all` aliases, and the profile is encoded in the signature's
  existing `chunk_policy` field, so an opt-in index is never mistaken for the reference
  layout and the default profile's bytes and Gate D schema are unchanged (`ffd13fa`)
  (`#sagwiki-B3 #sagwiki-B4 #sagwiki-B6`).
- `sag2_index::walk::{select, WalkPolicy}` and `sag2-cli build --walk-policy` — an opt-in
  directory selector that skips dot-directories at any depth, keeps only known
  Markdown/text/code/config extensions, applies `.gitignore`/`.sagignore` without requiring
  a `.git` directory, and fails closed on an unreadable or malformed rule file; it is refused
  for a JSONL input and the default walker is unchanged (`0047b8c`) (`#sagwiki-B7`).
- `sag2_core::chunk::line_column`, `Hit::line_column` and `sag2-cli search
  --with-line-columns` — the 1-based line and code-point column of a hit's first span,
  derived at read time from the document text (a materialised index's stored document or a
  contentless index's sha256-verified source) and never stored; the default hit line is
  byte-identical (`3c4dab6`) (`#sagwiki-B8`).
- `CorpusIndex::search_files_page` and `SearchPagination { total, page, page_size }` — one
  row per file (its best chunk) with the distinct-document total, a `(score, id)` window over
  the whole match set so a page holds the files the unpaged ranking would place there, a
  1-based page clamped to the last page and a `page_size` of at least one (`9180c59`)
  (`#sagwiki-B9`).
- `SearchOptions::product()`, `SearchResult::top(limit)` and
  `SearchResult::distinct_files(limit)` — W's cheaper product preset (`candidate_k = 50`,
  one expansion hop; seeds and expansion terms unchanged) and the two shaping helpers
  (order-preserving truncation, at most one candidate per document); `Default` keeps the
  reference's values (`de5eecb`) (`#sagwiki-B10`).
- `FinalRanking::{Dpp, Relevance}` and `SearchOptions::final_ranking` — `Relevance` keeps the
  last judge round's `ranked` order, truncated to `candidate_k`, with no DPP near-duplicate
  pass; `Dpp` stays the default, so the default `ranked_ids` are unchanged (`9b93d4b`)
  (`#sagwiki-B11`).
- `Oversized::{Error, Skip}` (via `BatchedJudge::with_oversized`) and
  `RoundUsage::skipped_ids` — `Skip` omits an over-budget candidate, scores the rest of the
  round and reports the omitted ids; `Error` is the default, and the Gate C JSON shape is
  unchanged because it does not read the new field (`0dc70ba`) (`#sagwiki-B12`).
- `BisectTransport<T>` — an opt-in `Transport` decorator (for a live transport, not a
  journal/replay one) that splits a batch rejected for too many questions, re-sends each half
  and merges the answers; it matches HTTP 400/413/422 and the provider's question-count
  phrases, stops at a single rejected question, and costs at most `2n - 1` requests for `n`
  questions (`60b9df6`) (`#sagwiki-B13`).
- `sag2_cli::options::MAX_QUERY_CHARS` — `search` refuses a query over 2000 code points at
  the CLI boundary; an empty (or punctuation-only) query stays legal, so the library and the
  reference's empty-query result are unchanged (`f5a3490`) (`#sagwiki-B15`).
- `sag2-cli search --json` — one compact JSON report per run: the request context (`index`,
  `profile`, `mode`, `judge`, `limit`) and one object per hit with `document_id`, `title`,
  `score`, `jev_score`, `fusion_score`, `path`, `start_char`, `end_char` and `sha256` (`null`
  where the index has no path map); floats use CPython `repr`, `--with-line-columns` adds
  `line`/`column`, and text output is unchanged without the flag (`7d4c7ae`) (`#sagwiki-B19`).
- `sag2::source::Source` (`source_id`, `path`, `version`, `start_char`, `end_char`,
  `content`) and `Source::read` — the content-stable citation type over a sha256-verified
  source read: offsets are the file's code points, an inverted or past-the-end range is
  `SourceError::Range`, and `source_id` stays stable while the file's bytes do (`c8ddc6d`)
  (`#sagwiki-B20`).
- `sag2::tools::{read, grep, list}` with `ReadResult`, `GrepRequest`/`GrepResponse`,
  `ListRequest`/`ListResponse` and `ToolError`, the `read`/`grep` CLI subcommands, and
  `sag2-cli build --source-dir <dir>` — offsets and lengths are the file's code points,
  `grep` matches come in stable file then position order (with `grep -w`/`-x` word and
  whole-line semantics), and each response is capped by its code-point budget
  (`READ_MAX_LENGTH` 10,000 for read, `GREP_CHARACTER_LIMIT` 2,000 for grep), reporting
  `has_more`/`truncated` rather than shortening silently; `--source-dir` builds the
  contentless layout against an existing tree so the tools, `search` and the MCP server can
  address its files (`13d187f`, `07627ce`) (`#sagwiki-B21`).
- `crates/sag2-mcp` — a newline-delimited JSON-RPC 2.0 stdio server exposing `sag2_search`,
  `sag2_read`, `sag2_grep` and `sag2_list`, all annotated read-only; `sag2_search` reuses the
  per-file BM25 shape and returns `locations` as path/offset/length in the code points
  `sag2_read` accepts, a `path`/`exclude` argument only narrows the scope, and no tool
  writes, moves or deletes (`91c12fc`) (`#sagwiki-B23`).

### Changed

- The `async` feature no longer enables `futures-core`; `sag2` lists it as a dev-dependency
  for `tests/async_api.rs` alone. A consumer that obtained `futures-core` through `sag2/async`
  must depend on it directly (`5617057`) (`#fix-001`).
- `sag2-index`'s build borrows the corpus rows and keys duplicates by digest instead of
  cloning them: peak RSS at `docs=8000,words=400,seed=7` falls from 128,232 to 91,668 KiB
  (−28.5 %) on one machine (`e42a83d`) (`#fix-005`).
- `verify`'s module is split along gate boundaries — `crates/sag2-cli/src/verify.rs` keeps
  the command and `verify/{manifest,preflight,report,gate_a,gate_b,gate_c,gate_d,values,
  support}.rs` holds one module per concern, the four gates apart — and `sag2-index`'s `open`
  into `open/{options,error,forensics,decide}.rs` with `QueryCache` in `cache.rs`.  Every
  module is private, so no public path changed, and the four gate reports are byte-identical
  (`bccebbc`, `db272d5`, `ea43b1f`, `a71cec9`) (`#fix-022`).
- `THIRD_PARTY.md` is regenerated at the final tree (260 crates), the licence allowlist in
  `deny.toml` is narrowed to the licences the lockfile needs, `sources` is checked, and an
  `ignore` entry whose advisory no longer applies fails the job (`unused-ignored-advisory =
  "deny"`) (`49d39ec`) (`#fix-003`).
- The B18 query-cache materialisation is **not adopted**: on a 2,000-document synthetic
  corpus, a memo cut warm p50 from 0.026/0.094/0.176 ms to 0.0016/0.0092/0.0204 ms at limit
  10/50/100, but each entry is 26/132/263 KB and the 2,048-entry cache has no global byte
  bound (51/257/514 MiB), so a 0.03–0.16 ms absolute saving did not justify the exposure;
  nothing shipped, and contentless indexes were excluded anyway
  (`plans/sdd/sagwiki-borrowings/progress.md`, "B8 / B18 result") (`#sagwiki-B18`).

### Fixed

- The gates and `multilingual` jobs: the job names and line endings that broke them
  (`e688b14`), the clippy 1.100 lint (`c1a43a2`), the gates job's cache path (`c8f434e`)
  (`#fix-001`).
- A hot rollback journal is verified on a copy beside the index — in the directory
  `.<file name>.sag2-index-verify-<pid>-<n>`, removed when the verification ends; a process
  killed hard during it leaves the directory, which holds only a copy and is safe to delete
  (`977afb5`) (`#fix-013`).
- A source row naming a FIFO, a device or a directory no longer blocks `search`: the location
  is refused before it is opened (`6b6c8b9`) (`#fix-014`).
- A search that overruns the judge budget fails when the refusal it expects does not come,
  and a wait's timeout pins its permit's return (`a72fe54`, `c2a4b27`) (`#fix-009 #fix-018`).
- A cut-off response body ends the request after one attempt with `JudgeError::Transport {
  kind: Connection, attempt }` (`2c8e8de`); a non-UTF-8 body writes nothing for any status, a
  200 whose body is no response logs one failure line, and a failed journal write ends the
  request naming the directory (`402d917`, `c7c3f6a`, `6866611`) (`#fix-002`).
- Gate A counts a case as passed by the verdict, not by the capped failure store, which is
  trimmed on every exit (`932c478`, `374bd6f`); the test that restated two constants is gone
  (`57b3f8e`); every code suffix and code file name is proven to reach the code branch
  (`c71075f`) (`#fix-015 #fix-024 #fix-017`).
- Bumped `pin-project-lite` from yanked `0.2.17` (`6dab6e8`) to `0.2.19` in `Cargo.lock` and
  refreshed `THIRD_PARTY.md` (`#ci-lints`).

### Reference divergences

Behaviour that is deliberately not the reference's. Each entry names the reference's
behaviour, the port's, and the reason.

- **A contentless index's `source_files.path` is confined to the source tree.** `sag2.py:541`
  joins the stored value with `Path.__truediv__`, so an absolute value replaces `source_dir`
  and a `..` component walks out of it; the reference reads whatever file the row names —
  serves it when its digest matches, and otherwise tells whether the file exists — and blocks
  in `open()` on a FIFO with no writer. The port refuses such a row with `QueryError::SourcePath`:
  an empty, absolute, drive-prefixed or `..` value before the filesystem is touched, and any
  location that is not a regular file before it is opened; a file is read through at most its
  announced length. The builder is unchanged and stores whatever path a row names; only
  `search` refuses. A symlink stays readable exactly as the builder reads it at build time —
  the check is on the stored value's components — so a link can lead out of the tree only
  when the tree already contains one. Reason: an index from someone else must not make
  `search` read arbitrary files. No parity fixture stores such a path; the differential's
  absolute-path row is differential-only, and the run asserts the divergence on both sides
  (`0f32280`, `c55f6d1`, `6b6c8b9`; `tools/differential/README.md`) (`#fix-014`).
- **A directory symlink in a directory corpus.** The reference's tree walk does not descend
  into a symlinked directory, `sag2-cli build --input <dir>` follows it, and `sag2-bench build
  --input <dir>` stops with "Is a directory" (exit 3). Recorded, not changed: the differential
  asserts the reference's and `sag2-cli`'s walks and `sag2-bench`'s exit status
  (`tools/differential/README.md`) (`#fix-017`).
- **The judge over HTTP departs from `model_api.py` where the reference dies or lets an error
  escape.** A cut-off response body ends the request as `JudgeError::Transport { kind:
  Connection, attempt }` after one attempt, where the reference's `ClientPayloadError`
  escapes, and it leaves an attempt file where the reference leaves none; a non-UTF-8 body
  under a retried status is retried (the reference dies at `model_api.py:70`); a record whose
  `response` is not an object gets the "Inspect the saved …" sentence (the reference dies on
  `AttributeError`, `model_api.py:106`); a 200 whose body read times out is retried, an
  attempt file per attempt and no record until an intact attempt (the reference dies on that
  file's `json.loads(None)`); an un-followed 3xx is a status error where the reference would
  decode a JSON body under it as a success; the `usage` decode is stricter than
  `sag2.py:904-905` (`decode`'s doc, `crates/sag2-http/src/decode.rs`), and a cancelled attempt
  leaves no record (`AttemptRecord`'s doc, `crates/sag2-http/src/transport.rs`) (`3c299cd`,
  `2c8e8de`, `6bb8286`, `6866611`) (`#fix-002`).
- **A panicking judge and an abandoned search surface alike, as `AsyncError::Cancelled`.** The
  reference gathers a round's batches with `asyncio.gather` (`sag2.py:909` over `score_batch`,
  `:881-883`): cancelling the task ends the coroutines, and an exception raised inside the
  judge propagates as that exception.  The port reports both outcomes as the one variant — the
  mapping predates this change, and `crates/sag2/tests/async_api.rs` pins it (`059c030`)
  (`#fix-018`).
- **The eviction order of the query cache is unobservable.** The reference's T09 asserts the
  `OrderedDict` order `[1, 3]`; the port documents eviction order as unobservable and pins
  which entries survive and which call is a miss (`1a593c4`, `03fe937`) (`#fix-003`).
- **The bundled SQLite 3.50.2 stays at the reference's version under RUSTSEC-2026-0459 /
  CVE-2026-119375.** The advisory's fix needs `rusqlite` 0.41 and SQLite ≥ 3.54, and with
  them Rust 1.89 — above MSRV 1.88 — and a change of the bytes the gates certify. The advisory
  is carried by one documented `ignore` entry in `deny.toml`; the reachable path is closed by
  refusing a `-wal` sibling or a WAL-mode index before SQLite opens it (`091d163`, `49d39ec`)
  (`#fix-003 #fix-025`).

### Certification instrument

- **The differential harness runs the reference under Python 3.10** — the certification host's
  interpreter (CPython 3.10.18) with the reference's packages, although the reference declares
  `requires-python = ">=3.11"`: with stubs (`tiktoken`, `pyuca`) and a backport of
  `hashlib.file_digest`, a documented deviation of the certification instrument.  It is stated
  where the harness is: `tools/differential/README.md`, "Reference environment" (`11c6929`)
  (`#fix-017`).

### Compatibility decisions

- **Python bindings are descoped; the CLI is the interface.** Decision D2 of the audit-fix
  plan (`plans/fix-2026-11-24-audit.md`, outside this repository): the design's P4 made a
  wheel and `pytest -q` against the read-only reference the acceptance; that exit criterion
  is withdrawn. Delivered instead: `cargo deny` behind `deny.toml`, `THIRD_PARTY.md`,
  Dependabot, and the reference test suite's behaviours that had no Rust-side check ported
  as Rust tests — the query cache's key semantics and eviction, the English initials in
  `SENTENCES`, the judge's token budgets (`b304d5b`) and the async cancellation contract, the
  permit held until the blocking task ends and a panic reported as `Cancelled` (`059c030`)
  (`1a593c4`, `03fe937`) (`#fix-003`).
- `BuildError` gains `WalBeside { path, wal }` and `WalMode { path }` and is not
  `#[non_exhaustive]`: a downstream exhaustive `match` on it stops compiling (`091d163`)
  (`#fix-025`). `OpenError` gains the same two variants and is already `#[non_exhaustive]`.
- `Judge` gains the defaulted methods `canceller` and `end_round`, and `Transport` the
  defaulted `end_round`: an implementor compiles unchanged, and a wrapper that forwards must
  delegate both, or the cancellation of an abandoned search stops at it (`9b31ac2`, `2d44675`,
  `8eacb0d`) (`#fix-018`).

## [0.2.0] - 2026-11-22

### Added

- `CorpusIndex::retrieve_with_decision`, `Retrieval` and `PruningDecision` —
  the hop-0 retrieval plus the outcome of the pruning branch
  (`sag2.py:500-520`): `NotAttempted` when a precondition fails, `Rejected`
  when the restricted ranking fails the acceptance test, `Accepted` when it is
  used. The decision is cached with the ranking it produced. This is the
  observable the query-result differential needs to tell "both pruned" from
  "both fell back" (`#Q-1`).
- `CorpusIndex::query_terms` — the query-side token stream with the index's own
  pipeline, copied out of the memo. `match_query` and `expansion_terms` already
  use it; a machine-readable dump had no way to name the terms it probes
  (`#Q-1`).
- `ExpansionTerm::idf` — the inverse document frequency the unweighted score
  multiplies, stored instead of recomputed by a consumer (`#Q-1`).
- `sag2-bench dump` — a TSV dump of the query-result surface (hop-0 ranked ids,
  document ids and score bits; the pruning decision and ids; `frequency(term)`;
  `expansion_terms` counts and float fields; each per-term restricted ranking;
  the `retrieve_expansion` interleave) with `--max-hops 0|1`. No product CLI
  output changes; `sag2-cli search` is untouched (`#Q-1`).
- `tools/differential/run.py --with-queries` / `--prune-corpus` — a
  query-result differential: the port's `sag2-bench dump` against the reference
  driven in-process with the real `native/sag_rank.c` extension. Ids, order,
  counts and strings are exact; every float is compared by `f64` bits with ULP
  distance on mismatch. `--prune-corpus` adds a corpus that makes the pruning
  branch accept and asserts that decision. Both flags default off (`#Q-1`).
- `sag2-bench search-dump` — a TSV dump of the judge loop under a shared
  deterministic judge (`--judge parity`): `baseline` ids, the final
  `candidates` with `hop`/`jev_score`/`fusion_score`/`previous_jev_score`,
  every `RetrievalTrace` and `JudgeTrace` field as compact JSON, `usage` and
  `algorithm`, with `--max-hops 0..=2`, `--candidate-k`, `--seed-k` and
  `--expansion-term-limit`. It writes the `term_scores` key set the reference's
  `expansion_terms` record carries (no `idf`; Q-1 compares that factor) and the
  error identity of a failed search. `sag2-cli` output is untouched (`#Q-2`).
- `sag2-bench search-dump` also emits the judge's own input:
  `judge.pool.ids` (the ordered pool), `judge.pool.values` (the `jev_score`
  each pooled id carried, `null` before a round scored it) and
  `judge.evidence.records` (id, title, score and the hop-2
  `previous_jev_score` attach). `JudgeTrace.scores` is `ranked(retained)`, so
  without these the pool order, a duplicate-replace value in `merged_pool` and
  the hop-2 attach were unobservable (`67d58b9`). The dump/parse patterns are
  exhaustive over the loop structs, so a new field is a compile error, and
  `--candidate-k` above `i64::MAX` is a usage error like the sibling `query`
  parser.
- `CorpusIndex::corpus_fingerprint()` — the corpus sha256 the validated
  `metadata.signature` certifies, parsed by the signature module instead of by
  a second hand-written parser in a consumer (`67d58b9`).
- `tools/differential/run.py --with-judge` / `--max-hops` — a judge-loop
  differential: the port's `sag2-bench search-dump` against `search_sag2`
  driven in-process by a duck-typed judge with only `score`
  (`judge_reference.py`). Both judges compute
  `(sum(utf8(title + "\n" + content)) % 997) / 997.0` as `"parity-stub"`, so
  `jev_score`, `ranked()`, the pool, the hop-2 split and the DPP head are
  directly diffable. Every id list is exact and every number is compared by
  `f64` bits; the corpus fingerprint is asserted before each configuration's
  reference run. The matrix is `max_hops {0,1,2}` × the reference's defaults ×
  one non-default parameter set, over the five seeds. Defaults off (`#Q-2`).
- `sag2-bench search-dump --context <file.json>` and its `judge.payload.*`
  rows — the multi-turn `context` observation surface
  (`plans/context-parity.md`). `ParityJudge` now delegates to the real
  `BatchedJudge` over a recording `Transport`, so the state construction, every
  question and the token packing run through the production code path; each
  request is emitted as `judge.payload.state` (the exact serialised state),
  `judge.payload.state_sha256`, `judge.payload.questions` (the batch's ordered
  questions as one compact-JSON object), `judge.payload.heading` (one
  `candidate_heading` flag per question) and `judge.payload.batch` (recorded,
  never compared). The context file is `agentic_sag2.py:73-85`'s shape,
  type-checked strictly before the index is opened (a violation is exit 2),
  with extra top-level keys ignored and object key order preserved. The usage
  accounting stays the Q-2 contract (`requests` per round, no tokens, no
  batches), because the reference's tokenizer is a stub (#B2-p5).
- `tools/differential/run.py --with-context`, `reference/context.json` and the
  `context` manifest selector — a multi-turn differential
  (`plans/context-parity.md` §4-§6). Nine cells (`none`, `empty-history`,
  `empty-history-score`, `merge`, `merge-heading`, `history`,
  `hop2-score-note`, `unicode`, and a real turn-1 → turn-2 `chain`) run the
  reference's real `JevClient.score` (only `request` overridden) against the
  port's real `BatchedJudge`; every payload's state bytes, sha256, question
  bytes and heading flags are compared, and `contexts.check_branches` refuses a
  matrix that stopped exercising a branch. `ci_check.py` validates the cell
  list, every state hash, `max_hops`/branch expectation and the selector in
  both directions, re-derives the chain from the port's own turn 1, and
  replays the nine cells against the built index (#B2-p5).

- `CorpusIndex::warm()` — open the index's lazy query pool explicitly.
  `open_readonly` and `open_recorded` call it before returning, so an index
  opened for reading through either is queryable. `CorpusIndex::open` (the
  builder) and the decision-table `open()` do not: a build never queries, and
  `open()`'s only successful outcome is `Decision::Reuse`, which returns the
  index with the pool still cold. It stays public for a caller that builds an
  index and then serves it from several threads, where the open failure can be
  surfaced on the caller's own thread before the index is shared (`52d7f22`).
- `QueryError::Pool(OpenError)` — the lazy reader pool can fail to open its
  readers; before this variant that failure was unreachable from a query. It is
  reachable only through an index a cold-pool entry point returned:
  `CorpusIndex::open` (a build) or `open()` reusing an existing file, because
  `open_readonly` and `open_recorded` warm the pool before they return
  (`52d7f22`).
- `default_index_workers()` — the default for `IndexOptions::index_workers`:
  `std::thread::available_parallelism()` clamped to `1..=8`, or `1` when the
  platform does not report it (`64e67d7`). The clamp moved to `1..=16` once
  9–32 workers were measured — see the `default_index_workers()` entry under
  *Changed*.
- `ExistingIndex::hot_journal: Option<PathBuf>` — `inspect` reports a live
  SQLite rollback journal (classified by SQLite's own one-byte test: any
  non-zero first byte is hot, `sqlite3.c:63254-63257`; `a8054f6` used the
  eight-byte journal magic and `b1a7e83` widened it) instead of treating the
  interrupted file as unreadable (`a8054f6`).
- `ExistingIndex::tables: BTreeSet<String>` — every `sqlite_master` table of the
  inspected file, the evidence the positive ownership check reads. It is a field
  of a public struct, so a literal spelling every field must add it
  (`..Default::default()` keeps compiling). It is empty when a hot journal
  short-circuits `inspect` — the file is mid-write and cannot be read without
  writing — and ownership for that case is decided on a recovered copy instead
  (`073471e`, the pre-fix state: the accepting behaviour audit 2026-11-21 F5 found).
- `RebuildReason::HotJournal` and `OpenError::HotJournal { journal }` — the
  §3.4 decision table names the interrupted transaction instead of leaving the
  cause implicit in a generic read failure (`a8054f6`).
- `sag2-bench`, an offline benchmark harness with the `build` subcommand
  (`1c8dee0`), `query`/`recall` (`f4a7bcd`) and the A/B runner `ab.sh`
  (`bd17a42`). `build` reports deterministic counts and `DETERMINISM: OK` /
  `DETERMINISM: MISMATCH` (exit 3); it prints wall clock and peak RSS but gates
  on neither. The crate is `publish = false`: it is a measurement tool, not a
  deliverable (`1c8dee0`).
- `sag2-cli build --index-workers <n>`, forwarding
  `IndexOptions::index_workers` and refusing values below 1 (`ffdc164`).
- `sag2-cli search --query-mode lexical|phrase3`; `phrase3` is opt-in
  query-side behaviour, not derived from the index profile (`ee9f49a`).
- `IndexOptions::force`, `sag2-cli build --force` and `sag2-bench build
  --force` — write an index into an existing SQLite database whose tables are
  not part of the sag2 schema. Without it such a file is refused and left
  byte-identical (audit 2026-11-21 F5; the accepting behaviour at `073471e`).
- `OpenError::NotAnIndex { tables }` — the build refusal above names the
  foreign tables it would have written around.
- `OpenError::Directory(PathBuf)`, `ChunkError`, `DocumentIdx` and
  `MIN_CHUNK_CHARS` — the typed inputs behind F2/F3/F6 above. `Directory`
  carries the path and displays `is a directory`; `ChunkError::TargetTooSmall`
  is the reference `ValueError` (`chunking.py:66`); `DocumentIdx` is the
  absent/null/present `idx` model.
- `OpenError::IndexReplaced { field }` and `QueryError::IndexReplaced
  { field }` — a live handle whose file was rebuilt from another corpus fails
  instead of answering (`073471e`, the mixed-state behaviour F1 found).
- `QueryError::IndexUnreadable { source }` — a live handle's file changed and
  the identity could not be read (a `metadata` table dropped by another writer,
  an I/O error). The pool retries once, keeps the guard armed — the epoch is not
  committed — and reports this instead of a bare `Sqlite` error, so a caller can
  tell "reopen the path" from "a statement failed" (`eed5449`, audit 2026-11-21
  F1).
- `RebuildReason::SchemaDrift` and `OpenError::SchemaDrift { tables }` — a file
  that proves it is this build's index but whose tables are not the schema this
  build reads (a renamed or dropped column, a missing core table). A builder
  with `RebuildPolicy::OnCorpusChange` replaces the drifted tables and reports
  the reason when the decision table chose `Reuse` (the signature still
  matches); `RebuildPolicy::Strict`, which never writes, and the read-only
  `open` return the error instead; `RebuildPolicy::Always` rebuilds every file
  and reports its own reason (`CompiledIn`), never `SchemaDrift`. It is not
  `OpenError::NotAnIndex`: that one means someone else's database, and only
  `--force` overrides it (`b1a7e83`, `f18cdd9`, `80d298f`; the ownership check
  added).

### Changed

- `ascii_cut::flush` answers its buffer's `FREQ` membership question from the
  short ASCII key lists instead of the 257 096-entry blob. A flush buffer is a
  maximal run of single-character routes and is pure ASCII, and every key the
  blob holds is at most three code points, so the question is exactly "is the
  buffer one of `ASCII_FREQ2`/`ASCII_FREQ3`" (no pure-ASCII key is one byte)
  and a buffer of four or more bytes is `false` without a lookup. Which byte
  lengths have a list is one table (`src/ascii_keys.rs`, included by both
  `dict.rs` and `build.rs`) behind `dict::ASCII_KEY_LISTS`; both dispatch sites
  (`ascii_cut::is_short_key` and rule 3-4's `dict::ascii_key`) index it with a
  **constant** and keep the length literal, which compiles to the same code as
  indexing the lists directly — a call-through helper was measured 3.0% slower
  and rejected under R10, and the shipped form's release binary is `de5191d`'s
  up to 23 bytes of `.text` in `emit_block`'s unwind tail. `build.rs` **fails
  the build** naming the word if it would emit a pure-ASCII key that table
  cannot place, so raising `FREQ_MAX_CHARS` cannot silently drop a bucket
  (`FREQ_MAX_CHARS = 4` panics on `AT&T`: `pure-ASCII FREQ key "AT&T" is
  4 byte(s), but the short key lists cover [2, 3]`). P1 split `cut_run` before
  the change: the whole-buffer `dict::contains` was 3 722.6 ms of 5 376.5 ms
  `cut_run` CPU (69.24%) over 3 215 984 calls, **0** of them hits — 1 158 ns per call for an anchor binary
  search plus a linear window scan. C4 (control vs candidate, 5 interleaved
  rounds × 10 samples per arm, `docs=8000,words=400,seed=7`, 16 workers) builds
  in 1 727.9 → 1 440.0 ms: pooled 50-sample median difference **−287.9 ms =
  −16.66%** (round-median 16.78%, 5/5 rounds saving 278.4–295.5 ms), 20.60× the
  13.98 ms control-vs-control wider half-band, 32.7σ. Peak `VmHWM` falls
  ≈0.8 MiB (132 120 → 131 252 KiB median) because the anchor search no longer
  faults in the blob. Guards: each dispatch site carries a
  `#[cfg(debug_assertions)]` cross-check against the anchor search (on the buffers and rule 3-4 windows a build
  produces; the corpora's buffers are all misses, so it can only catch a false
  *positive* there); the invariant in both directions — that the lists hold
  exactly the blob's pure-ASCII keys — is
  `dict::tests::the_short_ascii_key_lists_agree_with_the_blob` (exact key sets,
  the whole printable 2-codepoint space through `contains_chars`, the whole
  3-codepoint ASCII space through `ascii_key`);
  `dict::tests::the_ascii_key_buckets_cover_every_emitted_list` and
  `ascii_cut::tests::every_generated_bucket_is_reachable_through_the_flush_dispatch`
  walk the table through both sites, so a bucket added without extending the
  dispatch fails a test instead of falling through; and `build.rs` is the
  build-time tripwire. `ascii_cut::tests::
  every_flush_buffer_is_answered_by_the_short_key_lists` compares the dispatch
  with the blob over 116 054 words (128 + 128² + 43³ = 79 507 over
  `[a-z0-9._%-]` plus `C#+`, 5 keys × 7 forms, 20 000 random 4–48-byte words,
  counted by the test itself); it is the only oracle with debug assertions off,
  and two mutations (the bucket lists swapped; the uncovered-length arm forced
  to `true`) fail it there with `the short key list answered wrongly for
  ["C#", "c#", …]` and `… for ["\0", "\u{1}", …]`, while in a debug build the
  same mutations trip the product assertion with `the short ASCII key list
  disagrees for "C#"` and `… for "\0"`.
  Neither mutation changes an artifact, and that is structural rather than a
  gap: a buffer starts at a position whose one-byte step is the fallback (no
  pure-ASCII dictionary entry is one byte) — i.e. where no `ASCII_WORDS` entry
  matched — and every pure-ASCII `FREQ` key *is* an `ASCII_WORDS` entry, so no
  buffer can equal one for any dictionary — the argument is structural (a
  buffered position has no `ASCII_WORDS` match; every pure-ASCII `FREQ` key is
  an `ASCII_WORDS` entry), not a property of today's `dict.txt`. The pure-CJK
  corpus never calls
  `cut_run` (P1 probe: 0 calls) and measures 1.62% slower — systematic, 5/5
  rounds, ≈8.2 standard errors, attributed to binary layout since the diff
  runs no code there — inside R3's +2% ceiling with about one standard error
  of margin; its artifact and statistics row are unchanged. Three earlier
  candidates were measured from the same base and reverted under R6 — the
  materialised DAG replaced by first-byte buckets (+0.88%, 0.61× the band), a
  stack `route` scratch (+0.49%, 0.79×) and the single-character fallback's
  frequency-1 score shortcut (+0.32%, 1.03×) — so the DAG, the `route`
  allocation and the `ascii_freq` call stay. Both corpora keep the canonical
  artifact sha256 (`dddbc75a…92c931` / `7bce1ed8…e4961`) and a byte-identical
  `index_statistics` row (`e75fcc4b…` / `7207f2e0…`), as does the
  2 000-document corpus (`c562ce9a…`, `c13b3419…`) (`#B2-ab`).
- Rule 3-4's `FREQ` membership query skips the ~4 000-anchor binary search for
  all-ASCII windows. An all-ASCII 2- or 3-codepoint window has a
  one-byte-per-code-point encoding, so `build.rs` emits the short ASCII keys as
  two ascending constant slices (`ASCII_FREQ2`, `ASCII_FREQ3` — today `C#`,
  `c#`, `C++`, `c++`, derived from the same `chars().count() <= 3 && value > 0`
  filter as the blob) and `dict::contains_chars` answers such a window by
  comparing it with the keys of its bucket (at most two short compares); a
  window with a non-ASCII code point can still be a key, so it falls back to
  the UTF-8 encoding plus `contains_bytes`. A dense bit table was measured
  first and replaced before release (QC F-001): it answered in one load but
  cost 264 192 B of `.rodata` (2 048 + 262 144) for four keys, and its
  3-codepoint half was never read on either corpus. R9 (control = that table's
  binary, 5 interleaved rounds × 10 samples per arm) measures the key list
  **18.7 ms faster** (1 732.5 vs 1 751.2 ms; 5/5 rounds, +1.07%) and the
  release binary sheds 257.5 KiB (23 742 432 → 23 478 720 B, `.rodata`
  15 616 444 → 15 352 252 B), so the shortcut's whole gain is 2332.4 → 1760.3
  ms = **−572.1 ms / −24.53%** (5/5 rounds saving 527.3–586.7 ms, 9.72× the
  58.8 ms control-vs-control wider half-band). Two guards keep the lists tied
  to the blob: `#[cfg(debug_assertions)]` requires the list and the anchor
  search to agree for every window the tokenizer asks about, and
  `dict::tests::the_short_ascii_key_lists_agree_with_the_blob` pins the four
  keys as exact lists (a dictionary rebuild that moves them fails) and sweeps
  the whole printable 2-codepoint space (95²) and the whole 3-codepoint ASCII
  space (128³ = 2 097 152 windows) against them; a list made to answer "true"
  for every window fails the debug check with
  `the short ASCII key list disagrees for [' ', ' ']`. `short_entries()` —
  Gate D's whole-key comparison — and `freq_contains` are untouched, so the
  table's key set and order cannot move. The pure-CJK corpus is
  unchanged-to-faster (3418.9 → 3411.2 ms, −7.7 ms / −0.22%, inside its
  14.6 ms band): its windows are non-ASCII, so they take the anchor search
  exactly as before. Both corpora keep the canonical artifact sha256
  (`dddbc75a…92c931` / `7bce1ed8…e4961`) and a byte-identical
  `index_statistics` row (`e75fcc4b…` / `7207f2e0…`); peak `VmHWM` is
  128.5 MiB (ASCII, 131 632 KiB) and 409.9 MiB (CJK, 419 772 KiB), both
  unchanged (`#B2-aa`).
- `prepare_row` records a document's diversity terms from the whole text alone;
  the per-chunk `diversity_tokens(chunk.content)` pass is gone. The union
  `sag2.py:373-376` takes is unchanged because chunk content is a span slice
  of that same text joined by non-alphanumeric `"\n\n"` gaps, so no
  alphanumeric run can cross a join. Two guards keep that premise from lapsing
  silently: `#[cfg(debug_assertions)]` asserts
  `diversity_tokens(chunk.content) ⊆ diversity_tokens(text)` inside
  `prepare_row`, and `crates/sag2-index/tests/diversity_subset.rs` pins it over
  the `corpora.py` fixture shapes plus empty/whitespace,
  3000–5000-character-word, `\r\n`, astral, combining, code-fence and
  multi-byte sentence-boundary inputs, on both the statistics chunking and the
  pathless `document.txt` rechunking; changing the join to the letter `"a"`
  fails the test with token `"ba"` (`#B2-y`). The debug differential
  (`tools/differential/run.py`) builds every seed corpus and gate C's search
  stage builds its corpora, so both run the assertion on real input (gate A
  only opens prebuilt fixtures, gate B is sortkeys, and gate D's default
  fixture is the tokenizer). 8000 documents
  (`docs=8000,words=400,seed=7`, `chunk_chars=2200`, 16 workers, 5 interleaved
  rounds × 10 measured samples per arm) build in 2457.4 → 2322.1 ms — pooled
  50-sample median difference **−135.3 ms = −5.50%** (round-median 5.06%, paired
  5.02%; every estimator 5.0–5.7%, all above R1's 3% floor), 5/5 rounds
  positive, 5.75× the control-vs-control wider half-band of 23.5 ms; 2000
  documents go 592.6 → 558.8 ms (−33.7 ms = −5.69%, 5/5 positive). Peak
  `VmHWM` falls by 736–892 KiB at 8000 (median −736, max −892) and by
  428–980 KiB at 2000 (median −980, max −428), ending at 131,920 / 87,820
  KiB, and both corpora keep the canonical artifact sha256
  (`dddbc75a…92c931` / `c562ce9a…59959e`) and a byte-identical
  `index_statistics` row (`e75fcc4b…` / `c13b3419…`).
- The `source_dir` (contentless) layout is now a supported read path. A
  contentless index needs `QueryOptions::source_dir` (`--source-dir` on
  `sag2-cli search`, `sag2-bench dump`, `sag2-bench search-dump`, and
  `sag2-bench build`); without it the open is the new
  `OpenError::SourceDirRequired`, replacing `OpenError::SourceDirUnsupported`.
  Reads rebuild each chunk from the document's code points with
  `sag2_core::source_content_from(spans)` after reading and sha256-checking its
  document **once per query**, so a chunk's body costs its spans rather than
  the whole document; the materialiser groups the ranked rows by `document_id`
  and fills every hit of one document before reading the next, so a query holds
  **one** document's buffer instead of every document it hit (24 documents ×
  2,000,000 characters, one chunk each: peak RSS 247,876 → 64,304 KiB, wall
  0.32 s → 0.23 s, dumps byte-identical; 100 hits in one 4.76 M-character
  document stay at 0.03 s). Failures are the typed `QueryError::SourceMissing`
  / `SourceIo` / `SourceChanged` / `SourceNotUtf8` / `SourceSpans`, never empty
  or lossy content. The tree is resolved once at open, so a relative/symlinked
  `--source-dir` reads and reports the same absolute path the reference does,
  and `CorpusIndex::source_dir()` returns that resolved path (not the caller's
  spelling).
  A materialised index clears the option at open, so a source tree supplied to
  it changes nothing. Gate D's `C6-source` fixture now also reads through the
  new path and compares every hit field with the direct-SQL oracle (that oracle
  shares the slicer and path join, so the independent cross-check is the
  `golden-source` replay, not this gate). `tools/differential/source_dir.py`
  compares the reference and the port in both directions plus nine mutation
  probes (out-of-range, inverted and negative spans are the documented
  divergences: Python clamps/indexes from the end, the port refuses) and a
  cross-query freshness probe. Its fixture's `multispan.md` chunk has three
  spans whose last gap is a repeated heading, not `"\n\n"`, so the committed
  body is the span join and a reader that ignored `spans` and sliced
  `start_char..end_char` fails the golden (`ci_check.join_discriminating_rows`
  refuses a golden without such a row).
- `default_index_workers()` clamps at 16 instead of 8 (`1..=16`). The
  8000-document corpus (`docs=8000,words=400,seed=7`, `chunk_chars=2200`)
  builds in 2,791 ms at 8 workers and 2,373 ms at 16 (median of two measured
  samples, 16 logical CPUs, **−15.0%**), for 123,948 → 130,712 KiB peak RSS
  (**+6,764 KiB = +6.6 MiB**); 24 / 32 workers regress to 2,444 ms / 2,453 ms,
  so the clamp stops at the measured knee rather than following the reported
  parallelism. Every worker count in 8 / 10 / 12 / 16 / 24 / 32 built the same
  artifact — `documents=8000 chunks=8000 freq_keys=2011 index_bytes=73007104`,
  `DETERMINISM: OK`, whole-file `sha256` `dddbc75a…92c931` — so the default is
  a throughput setting only. The 1.00× / 1.84× / 3.15× / 4.55× curve at
  1 / 2 / 4 / 8 workers (`64e67d7`) is the old-default measurement, taken when
  eight was the clamp and the largest count ever sampled. Recorded measurement
  (in the `sag2` harness workspace next to this checkout, not in this
  repository): `plans/index-workers-sweep.md` and
  `reviews/index-workers-sweep/sweep.md`.
- The query-result differential compares error *identity* instead of treating a
  two-sided error as agreement, so a port error is always a `query.error`
  divergence unless both sides failed with the same class and stable detail; it
  anchors the documented `repair_names` refusal to
  `sag2.py:672 retrieve_expansion -> sag2.py:418 repair_names -> sag2.py:411
  replace` (an unrelated `KeyError` is `query.reference_error` and fails the
  run), compares the refused query's already-produced expansion list, runs both
  `--limit 100` and `--limit 1`, and adds the empty, single-token and
  over-80-term query shapes.  `sag2-bench dump`'s error rows carry a
  cross-implementation class, `expansion.counts` carries an explicit
  name-presence flag, and the `pruning` row no longer repeats the hop-0 ids.
  A pure tie-order difference under the reference's code-point collator stub is
  recorded as reference-side `query.reference_collation`; the differential does
  not evidence UCA parity (Gate B `sortkeys` does).  The previous differential
  shape was introduced in `c6936f0` (`#Q-1`).
- `Document::idx` is a [`DocumentIdx`] (`Absent`, `Null`, `Text`) instead of
  `Option<&str>`, and `chunk_document` returns `Result<_, ChunkError>`. The
  enum keeps a missing `idx` key and an explicit `"idx": null` apart: the
  reference renders `str(doc.get("idx", position))` (`sag2.py:187`), so absent
  falls back to the row position (`"0"`) while null is `str(None)` = `"None"`
  — a serde `Option` collapsed them and wrote the position for both
  (audit 2026-11-21 F3). The CLI and bench loaders parse the two shapes
  distinctly; the gate replay keeps reading `chunks.jsonl`/`search_corpus.jsonl`
  where an absent key is exported as null (`export_golden.py:1420`), so no
  golden row changes. `chunk_document` now reports
  `ChunkError::TargetTooSmall` for a target below `MIN_CHUNK_CHARS` (2,
  `chunking.py:66`) instead of panicking (audit 2026-11-21 F2). `BuildError`
  gains `Chunk(ChunkError)`; it is not `#[non_exhaustive]`, so a downstream
  exhaustive match needs the new arm.
- `sag2-cli build`/`sag2-bench build` reject `--chunk-chars` below 2 (exit 3,
  exit 2) and `sag2-cli search --limit`/`sag2-bench query --candidate-k` reject
  values above `i64::MAX`: SQLite binds a signed 64-bit `LIMIT`, so the old
  `usize as i64` wrapped negative ("no limit") and the expansion interleave
  then walked ranks toward `usize::MAX` (audit 2026-11-21 F7). The library path
  saturates the binding at `i64::MAX` and bounds the interleave by the longest
  per-term list, so a `usize::MAX` limit terminates with the real row set.
- `IndexOptions::index_workers` defaults to the available parallelism clamped
  to `1..=8` instead of `1` (`64e67d7`; the clamp is now `1..=16` — see the
  *Changed* entry). Throughput only: the 8000-document
  corpus (`docs=8000,words=400,seed=7`) builds 12,891.4 → 2,769.8 ms (median
  of 2 measured samples, **4.65×**) at the then-default (8 on that machine)
  versus `--index-workers 1`, for 116,308 → 123,268 KiB peak RSS, and every kept
  and per-repeat artifact is the same whole-file `sha256` (`dddbc75a…`). The
  per-worker curve on the same corpus is 1.00× / 1.84× / 3.15× / 4.55× at
  1 / 2 / 4 / 8 workers — the **old-value-8 measurement**, made before 9–32
  were sampled (`64e67d7`, doc comment of `default_index_workers`).
  Recorded measurement (in the `sag2` harness workspace next to this
  checkout, not in this repository): `plans/b2i-index-workers-default.md` and
  `reviews/b2i-index-workers-default/i1.md`.
- The workspace `[profile.release]` is `lto = "thin"` with
  `codegen-units = 1` (`5461ff0`). It applies only when this workspace root is
  the build root; a host crate that depends on these packages keeps its own
  profile.
- MSRV is 1.88 (`rust-version` in `[workspace.package]`, and the `msrv` CI job
  now builds on that toolchain) (`e304fb3`).
- `QueryError` is now `#[non_exhaustive]`: adding a variant is no longer a
  breaking change, at the cost of one compile error at every downstream
  exhaustive match. `Pool` (`52d7f22`) is the variant that forced it.
- `OpenError` and `RebuildReason` are now `#[non_exhaustive]` for the same
  reason. Both already carried the hazard — `HotJournal` was added in
  `a8054f6`, so downstream exhaustive matches were already broken by that
  variant — and this is the one deliberate break that keeps every future
  variant from being another. No workspace crate outside `sag2-index` matches
  either type exhaustively. Migration is a wildcard arm on each; all three
  types in one snippet:

  ```rust
  match query_error {
      QueryError::Pool(inner) => report_pool(inner),
      other => report(other), // required now: `QueryError` is non-exhaustive
  }

  match open_error {
      OpenError::HotJournal { journal } => recover(journal),
      other => report(other), // `OpenError` too
  }

  match reason {
      RebuildReason::SignatureChanged { field } => report_field(field),
      other => report(other), // and `RebuildReason`
  }
  ```

### Fixed

- The judge-loop differential's failure-anchor table names the frames that
  actually raise. `MATCH_FRAMES` anchors `frequency`'s FTS5 statement at
  `sag2.py:579` — the `self.db.execute(` call; `:580` is that call's SQL literal
  and can never be a traceback line — and the hop guard's `ValueError` now
  requires both its `sag2.py:942` frame and its exact message, so that message
  synthesised at another site is a `DriverBug` (exit 3) instead of reference
  data (`a5b7bac`).
- The judge-loop differential anchors the reference driver's documented failure
  signatures to the `sag2.py` frames that raise them and records that call path
  with the error datum. A string-keyed `KeyError` is a documented refusal only
  on the `match_query`/`retrieve_expansion` -> `repair_names` -> `replace` path
  (`sag2.py:421`/`:672` -> `:418` -> `:411`), the anchor the query stage already
  used; an FTS5 parser message is documented only from a frame that executes
  `MATCH` (`sag2.py:446`/`:478`/`:693`, …). A materialisation `KeyError`
  (`seed["jev_score"]`, `sag2.py:606`) and a schema error such as
  `no such column: id` therefore raise `DriverBug` (exit 3) instead of being
  recorded as reference data, and `unknown special query:` matches the parser's
  real `unknown special query: ` text after the detail's whitespace collapse.
  Previously any quoted-string `KeyError` and any `no such column: `-prefixed
  `sqlite3` error were recorded, and the trailing-space prefix could never match
  (`af2e974`). `judge.pool.values` counts as content only when a carried round
  (index >= 1) holds a non-null `jev_score`, the same rule as the hop-2 evidence
  attach: round 0 is the pre-judge pool, so a shared hop-0 value no longer
  satisfies the vacuity guard and a lost carried value cannot hide (`af2e974`).
  The README now states that a build-only `run.py` invocation exits 3 from the
  pre-existing query-vacuity guard rather than 0.
- The judge-loop differential no longer treats a stage that ran and compared
  nothing as absent: the vacuity guards key on stage presence, so a run whose
  every query failed with the same identity is refused (exit 3) instead of
  exiting 0. The reference driver records only its documented exception classes
  and aborts on a driver bug, and a reference-side collation substitution is
  accepted only when the reference's tied terms are the code-point-sorted prefix
  of the tie run's union, so a substituted term the stub could not have selected
  is a port divergence (`67d58b9`).
- A directory passed as `--index`/`--output` is reported as `is a directory`
  (the documented exit code) instead of SQLite's `disk I/O error`, which named
  neither the path's shape nor a fix. The diagnosis is `OpenError::Directory`
  from `inspect`, so every open entry point and both CLIs share it
  (audit 2026-11-21 F6).
- A live `CorpusIndex` no longer mixes two corpora. `refresh_epoch` compares
  the persisted `metadata.signature`, `rust_index_metadata` and
  `index_statistics` with the facts the handle validated at open (a pool that
  was still cold re-checks them once when it opens its readers), inside the
  query's own read snapshot. An unchanged identity keeps serving — a rebuild of
  the same corpus changes no answer — while a rebuild from another corpus fails
  every read with `QueryError::IndexReplaced` instead of scoring corpus B's rows
  with corpus A's statistics, frequency memo, alias map and title phrases. The
  refusal is **latched on the pool** and the epoch is committed only with a
  verdict: every later read on every reader keeps refusing until the path is
  reopened (the first query of a handle whose pool is still cold reports the
  same refusal as `QueryError::Pool(OpenError::IndexReplaced)`, because it fails
  while opening its readers), and the first form of the guard assigned the epoch
  *before* the verdict, so the second call on a connection found an unchanged
  epoch and served the replaced file. An identity that cannot be read is
  retried once, reported as `QueryError::IndexUnreadable`, and leaves the guard
  armed. The handle's memos are consulted only behind the guard — the frequency
  map, the open-time statistics and the compiled alias pattern — so `frequency`
  cannot answer from its memo and `expansion_terms`' memo-only path is checked
  too. The `IndexReplaced.field` vocabulary is a signature component
  (`fingerprint`, `chunk_chars`, `index_schema`, `source_dir`, `chunk_policy`,
  `plain_text_default`), `signature`, `rust_index_metadata[.<key>]` or
  `index_statistics`; a whole-file swap that lands with an identical 16-byte
  header region is invisible to SQLite's pager epoch and is documented as
  undetectable (`b1a7e83`, `eed5449`; audit 2026-11-21 F1).
- The identity guard costs one snapshot per query, not one per helper call.
  `frequency` and `has_match` were first wrapped in their own read snapshot,
  which added a `BEGIN` + `PRAGMA data_version` + `ROLLBACK` to every expansion
  probe: measured on the fixture corpus, `query --max-hops 2` p50 moved 1.516 →
  1.568 ms (**+3.43 %**, 1.3 % band) — +52 µs across a query's probe burst —
  while the two queries that produce no expansion moved 0.0–0.5 µs, so the
  earlier claim that the unchanged path adds no SQL was false for those two
  paths. The pool now opens one session per public entry point
  (`expansion_terms`, `retrieve_expansion`, `retrieve`, the memo-only paths, …):
  the snapshot is pinned and the identity verified once, then every helper
  reuses it.
- Measured whole-path result of that hoist, with the revision pair named
  (`crates/sag2-bench/ab.sh`, fixture corpus, `query --max-hops 2`, `--repeat
  3`, three invocations per side, `index_workers` **8** and `index_bytes`
  **135,168** on both sides of every pair): against the intermediate design
  `b1a7e83..6c8e30f` — the hoist alone — p50 1.578 → 1.101 ms (**−30.2 %**) and
  qps 632 → 906 (**+43.3 %**); against the L1 base `073471e..6c8e30f` — the net
  — 1.515 → 1.093 ms (**−27.9 %**) and 657 → 913 (**+38.9 %**). A
  `6c8e30f..6c8e30f` self-run bounds the run-to-run band at 1.8 % p50 (1.118 vs
  1.105 ms), and six alternating ABAB invocations per side on one shared index
  keep the sides disjoint (base 1.503–1.531 ms, head 1.090–1.115 ms), so
  ordering does not explain the delta.
- The mechanism is the lock cycle, not the SQL. In `073471e` every
  `frequency`/`has_match` probe ran in autocommit, so each one re-acquired the
  database's shared lock and stat-ed `<index>-journal` and `<index>-wal`: a
  12-query pass issues 5,788 `fcntl` and 3,080 `newfstatat` calls, against 548
  and 460 once one session covers each entry point's burst. `--max-hops 0`,
  which stops after the first hop and issues no probes, is the control: 212 vs
  228 `fcntl`, p50 0.147 vs 0.144 ms. `b1a7e83`'s per-probe explicit transaction
  is the smaller effect — it keeps one lock but adds the `PRAGMA` and the two
  transaction statements. The reports are
  `target/bench-ab/073471e7fb7a..6c8e30f5f554/report.md` and
  `target/bench-ab/b1a7e8380d06..6c8e30f5f554/report.md` (gitignored;
  reproducible with `bash crates/sag2-bench/ab.sh <base> <head>`), and the raw
  syscall counts are in the L1 fix report beside this checkout
  (`reviews/b2l-index-health-and-parity/l1-fix2.md`, not in this repository).
- A hot rollback journal is classified the way SQLite classifies it: any
  non-zero first byte is hot, so a header torn to 1..7 bytes (or overwritten by
  a foreign file) reaches the rebuild or the `Strict`
  `OpenError::HotJournal` instead of failing later with a raw
  `SQLITE_READONLY_ROLLBACK`; a zero-length or zero-first-byte journal stays
  inert. The eight-byte magic was a subset of SQLite's test, which reads one
  byte (`sqlite3.c:63254-63257`) (`b1a7e83`, audit 2026-11-21 F4).
- `build --output notes.db` refuses an existing SQLite database that is not a
  sag2 index instead of creating the index inside the user's file and replacing
  a same-shaped `metadata` row; the file is left byte-identical. Ownership is
  proved **positively**, not by excluding unknown names, and three answers are
  kept apart. A table whose name is neither sag2's nor SQLite's own bookkeeping
  (`sqlite_*`: `sqlite_sequence`, and the `sqlite_stat*` tables `ANALYZE` or
  `PRAGMA optimize` write — SQLite reserves that prefix, so a user table cannot
  hide behind one) means a foreign database: refused, `--force` is the override.
  Sag2 names without proven provenance are the accidental shape (a user database
  whose only table is called `metadata` or `chunks`, or four forged tables under
  a signature that is not a signature) and are refused the same way. Provenance
  is structural: the signature *shape* proves origin only on a file that still
  has the four core tables, and a missing core table needs this build's
  `rust_index_metadata.format_version` — a lone `metadata` table holding an
  18-byte array of the right types proves nothing. A file that proves origin but
  whose tables are not the schema this build reads is **schema drift on a real
  index** and is rebuilt instead of refused (`RebuildReason::SchemaDrift`): the
  build recreates `chunks`, `chunk_fts`, `source_files`, `index_statistics` and
  `rust_index_metadata` on every build, and `metadata` when its columns drifted,
  so a renamed or dropped column, or a missing core table on a file that still
  records `format_version`, is repaired rather than sent to `--force`, which is
  for other people's databases. When a hot journal hides the table list —
  rolling it back is itself a write — the same verdict is taken on a private
  recovered copy, so a refused hot pair keeps its database *and* journal bytes.
  Only the writing decisions (`Build`/`Rebuild`) are guarded, a file with no
  tables is an empty database and is accepted, and `--force` /
  `IndexOptions::force` accepts the write deliberately without switching off the
  drift verdict (`b1a7e83`, `eed5449`, `f18cdd9`, `80d298f`; audit 2026-11-21 F5).
- A genuine index that has been `ANALYZE`d no longer looks foreign.
  `ANALYZE` (or an external tool's `PRAGMA optimize`) writes `sqlite_stat1`, a
  `sqlite_master` table the ownership allowlist did not include, so a real index
  was refused as `NotAnIndex { tables: ["sqlite_stat1"] }` — and no rebuild
  policy could repair that, only `--force`. SQLite reserves the `sqlite_` prefix
  for its own tables (`CREATE TABLE sqlite_…` is rejected), so every such table
  is bookkeeping and the check now accepts it: an analyzed index opens, reuses
  and rebuilds normally. `inspect` also tolerates a drifted provenance table
  (a renamed `metadata.signature`, or a `rust_index_metadata` without its
  `key`/`value` columns) instead of failing with a bare SQL error, so the
  rebuild below can repair it (`f18cdd9`, audit 2026-11-21 F5).
- A hot rollback journal is recovered instead of surfacing as a read-only pager
  failure. `inspect` reports `<index>-journal` when its first byte is non-zero —
  SQLite's own test, one byte rather than the eight-byte magic
  (`sqlite3.c:63254-63257`; `a8054f6` started with the magic and `b1a7e83`
  widened it) — and a zero-length journal from a clean `TRUNCATE`-mode commit
  is not hot; `RebuildPolicy::OnCorpusChange`/`Always` rebuild and return
  `OpenOutcome.rebuilt = Some(RebuildReason::HotJournal)`, while
  `RebuildPolicy::Strict` and the read-only entry points refuse with
  `OpenError::HotJournal { journal }` rather than a bare
  `SQLITE_READONLY_ROLLBACK` (`a8054f6`). That one-byte test also closes the
  reachability question audit 2026-11-21 left open as U4: a header torn to any
  length from 1 to 7 bytes with a non-zero first byte is hot, because the
  classification no longer needs eight bytes to exist.
- The build no longer pins `PRAGMA cache_size=-65536` (64 MiB). Both
  measurements kept it out: at 2000 documents it cost +9.69 MiB peak RSS and
  bought nothing (interleaved samples put dropping it 3.6 ms faster at the
  median, `9c69dc6`); at 8000 documents on a 69.6 MiB artifact, `-65536` was
  57.7 ± 19.3 ms (1 SE) faster than SQLite's default for +64.5 MiB peak RSS
  (116,176 → 182,194 KiB, i.e. 113.5 → 177.9 MiB), and `-16384` was inside the
  noise band (−28.1 ± 19.3 ms) for +14.6 MiB, so the default cache (~2 MiB)
  stays (`f824134`).
- Chunk content is sized to its exact UTF-8 length before it is filled. The
  previous `String::extend` path pre-reserved the *character* count and doubled
  capacity on multibyte text, and one slack buffer per document stayed resident
  until the insert loop ended: −2,342 KiB peak RSS at 2000 documents, chunk
  bytes unchanged (`2296dc8`, fixing the buffer sizing introduced with the
  borrowed-slice chunker in `ffdc164`).
- The shared query cache publishes `sag_stats` under the generation the caller
  read **before** the SQL ran, so a reader that observed a concurrent write
  cannot install a stale statistics blob; `prime_stats` was dropped because the
  generation guard already makes a cold-hop stampede safe (`543d9f2`).
  Responses are unchanged — the guard closes a cache-poisoning window, not a
  ranking difference.
- `sag2-cli search --query ""` — or any query whose tokenisation is empty, such
  as `"?!"` — reports `hits: 0` and exits 0 on both paths. The non-judge path
  handed the empty expression to FTS5, which rejects it (`fts5: syntax error
  near ""`, measured on the vendored SQLite 3.50.2), so the same query exited 3
  without `--judge` and 0 with `--judge oracle`, whose `sag2::search` returns
  early on an empty expression. The reference breaks out of `search_sag2`
  before retrieving when `match_query` produced nothing (`sag2.py:956`), so "no
  candidates" is its answer and the guard belongs at the CLI's retrieval call
  (`ee9f49a` added the unchecked path, audit 2026-11-21 U2).
- `chunk_document` resolves a trailing separator the way `PurePath` does. The
  last component came from `rsplit('/')`, so `"x.md/"` ended in an empty
  component: its suffix was `""` and the row took the plain-text branch, while
  the reference's `Path("x.md/")` drops the separator, sees `.md` and parses
  Markdown headings (`chunking.py:67`). That row produced one fewer chunk, a
  `""` heading, a whole-document span and different statistics than the
  reference. `file_name` now skips empty and `.` components like `PurePath`, so
  `x.md/`, `./x.md/` and `x.md/.` are Markdown while `.md/`, `.markdown//` and
  `/` stay suffix-less and `x.md/ ` still ends in a space component. Found by
  the seeded differential harness's trailing-slash anchors (B2-n H1: 19
  divergences on the old resolver, 0 after,
  `reviews/b2n-differential-fuzz/n1-fix.md`).

### Reference divergences

Behaviour that is deliberately not the reference's, measured rather than
assumed.  Each entry states the environment it was measured in, so the figures
do not depend on an out-of-tree report.

- **A `source_dir` build does not verify a recorded file hash.** `sag2.py:258-262`
  re-reads every source file and raises "Source changed since indexing" when its
  sha256 no longer matches the `source_files` row. The port's `Document` carries
  no sha256 (`build.rs:52-61`), so the check is inexpressible at build time, and
  the hash it writes to `source_files` always describes the bytes it just read.
  A stale `source_dir` build is still refused, at **read** time: the contentless
  reader opens that layout, reads each source file once per query and compares
  it with `source_files.sha256`, reporting `QueryError::SourceChanged` when they
  differ (the differential's `byte_change`, `file_truncated` and
  `sha256_tampered` probes pin it). Divergence U3 of audit 2026-11-21: the
  build-time check is recorded rather than implemented; the read-time check is
  implemented.
- **`NamePattern` folds one character at a time, which is what the reference
  does — except where its table is newer.** The reference compiles the pattern
  with `IGNORECASE` alone (`sag2.py:314-326`), which is the `regex` module's
  default V0 mode: *simple* case folding, one pattern character to one input
  character. `FULLCASE` is not set, so `ß`, `ẞ` and `ﬁ` do not satisfy `ss`/`fi`
  — measured through `CorpusIndex.repair_names` itself, where adding `FULLCASE`
  makes those pairs match and the reference does not add it. The sweep ran in
  the reference's own pinned environment: **CPython 3.12.13**,
  **`regex` 2026.9.29** (`SAG-Benchmark/sag2/requirements.txt` pins that version
  and `pyproject.toml` requires Python `>=3.11`), `DEFAULT_VERSION` V0. Scanning
  all 0x110000 code points with the port's own `casefold` table, the two rules
  differ on **158 ordered (79 unordered) pairs**, every one in the direction
  "reference matches, port does not" — **0** in the other direction. Six involve
  a multi-character `casefold`: `İ`↔`i` (U+0130/U+0069, both directions) and
  `ß`/`ẞ`↔U+1DF95 (U+00DF/U+1E9E against U+1DF95, both directions; the port's
  Unicode 15.0 `casefold` expands `ß` and `ẞ` to `ss` and leaves U+1DF95
  unchanged). The other 152 are one-to-one pairs: 150 relate two code points
  that the port folds to themselves (case pairs from a Unicode version newer
  than its `casefold` table, e.g. U+019B/U+A7DC and the U+10D50 family), and 2
  are the Turkic `I`↔`ı` pair. These figures are version-specific:
  `regex.VERSION1` includes `FULLCASE`, and `regex.DEFAULT_VERSION` is a mutable
  module global, so a library bump or a `VERSION1` default would change the
  folding mode and the set. (The earlier CPython 3.10.18 / `regex` 2026.9.3
  run — not the reference's environment — saw 114 ordered / 57 unordered pairs
  and only the `İ` multi-fold class.)
  On a divergent pair the reference's match cannot substitute a *different*
  target: `sag2.py:411` looks the run up as `aliases[source.casefold()]`, and
  the run's casefold differs from the matched key at exactly that character, so
  the reference raises `KeyError` while this port matches nothing there and
  leaves the text unchanged. One overlap can still differ: with aliases that
  overlap, the reference's longest-first alternation can match a longer run and
  then miss its casefold (`"Ƛ-z "` with keys `ƛ-z` and `Ƛ`: `KeyError:
  'Ƛ-z'`), while this port matches the shorter literal alias `Ƛ` and
  substitutes it. That substitution is what any overlapping alias map already
  implies (the matched run's own casefold is a key); emulating the reference
  would mean embedding a second, version-dependent folding table whose only
  added outcome is that error. The divergence is recorded rather than
  implemented (`29b0738`, audit 2026-11-21 U1).

### Compatibility decisions

This stream added variants to public enums that were not `#[non_exhaustive]`
(which breaks downstream exhaustive matches) and fields to public structs that
have no attribute (which breaks a literal that spells every field). The verdict
recorded for each public type that gained members:

| Type | Hazard | Decision |
|---|---|---|
| `QueryError` (`sag2-index`, re-exported by `sag2`) | `Pool` was added in `52d7f22`, a breaking change for every exhaustive match | **Marked `#[non_exhaustive]`.** One deliberate break now instead of one per future variant. No workspace crate outside `sag2-index` matches `QueryError` exhaustively (the `sag2` facade only wraps it with `From`, and `SearchError`/`AsyncError` match on their own variants), so the cost inside the workspace is zero. Counter-evidence: callers who want the compiler to enumerate every failure lose that, and a wildcard arm can silently swallow a new variant — accepted for a pre-1.0, unpublished crate where the alternative is an unpredictable compile break on each release. |
| `OpenError` (`sag2-index`, re-exported by `sag2`) | `HotJournal` was added in `a8054f6`, a breaking change for every exhaustive match, and every future variant would be another | **Marked `#[non_exhaustive]`.** One deliberate break now instead of one per future variant. No workspace crate outside `sag2-index` matches `OpenError` exhaustively (the `sag2` facade only constructs it, and `sag2-cli` handles one rebuild-refusal variant with an `Err(error)` fallback), so the cost inside the workspace is zero. Counter-evidence: callers who want the compiler to enumerate every failure lose that, and a wildcard arm can silently swallow a new variant — accepted for a pre-1.0, unpublished crate where the alternative is an unpredictable compile break on each release. |
| `RebuildReason` | Same hazard, already realised: `HotJournal` was added in `a8054f6` | **Marked `#[non_exhaustive]`.** Its matches are usually `match reason { … }` over a small, closed set of causes; callers that intend to handle every reason must now write the wildcard arm — the one-time cost of every future reason compiling without a downstream edit. No workspace match is exhaustive, so the cost inside the workspace is zero. |
| `ExistingIndex` | Not an enum: a `pub struct` with all-public fields. Adding `hot_journal` (`a8054f6`) breaks a full struct literal, which is the analogous break | **No attribute.** `#[non_exhaustive]` on a struct forbids literal construction *entirely*, a larger break than field addition. `inspect` is the intended producer, the struct derives `Default`, and `ExistingIndex { file_exists: true, ..Default::default() }` keeps compiling across field additions; only a caller spelling every field is affected, and that caller must be updated deliberately. |
| `IndexOptions` (`sag2-index`) | Not an enum either: a `pub struct` with all-public fields, and `force` was added to it in this stream (`b1a7e83`) — the same hazard as `ExistingIndex` | **No attribute.** Same reasoning: `#[non_exhaustive]` would forbid the `IndexOptions { rebuild, ..IndexOptions::default() }` construction every caller uses, while a field addition only breaks a literal that spells every field — and that literal must add `force: false` deliberately (the mechanical part of this change). |
