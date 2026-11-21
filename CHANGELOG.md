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
  platform does not report it (`64e67d7`).
- `ExistingIndex::hot_journal: Option<PathBuf>` — `inspect` reports a live
  SQLite rollback journal (a journal whose header is SQLite's journal magic)
  instead of treating the interrupted file as unreadable (`a8054f6`).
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
- `OpenError::IndexReplaced { field }` and `QueryError::IndexReplaced
  { field }` — a live handle whose file was rebuilt from another corpus fails
  instead of answering (`073471e`, the mixed-state behaviour F1 found).

### Changed

- `IndexOptions::index_workers` defaults to the available parallelism clamped
  to `1..=8` instead of `1` (`64e67d7`). Throughput only: the 8000-document
  corpus (`docs=8000,words=400,seed=7`) builds 12,891.4 → 2,769.8 ms (median
  of 2 measured samples, **4.65×**) at the default (8 on that machine) versus
  `--index-workers 1`, for 116,308 → 123,268 KiB peak RSS, and every kept and
  per-repeat artifact is the same whole-file `sha256` (`dddbc75a…`). The
  per-worker curve on the same corpus is 1.00× / 1.84× / 3.15× / 4.55× at
  1 / 2 / 4 / 8 workers (`64e67d7`, doc comment of `default_index_workers`).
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

- A live `CorpusIndex` no longer mixes two corpora. `refresh_epoch` compares
  the persisted `metadata.signature`, `rust_index_metadata` and
  `index_statistics` with the facts the handle validated at open (a pool that
  was still cold re-checks them once when it opens its readers), inside the
  query's own read snapshot. An unchanged identity keeps serving — a rebuild of
  the same corpus changes no answer — while a rebuild from another corpus fails
  every read (`retrieve`, `frequency`, `has_match`, `materialize`) with
  `QueryError::IndexReplaced` instead of scoring corpus B's rows with corpus
  A's statistics, frequency memo, alias map and title phrases. The unchanged
  path adds no SQL: the identity is compared only after the `data_version`
  sample the pool already took reports a commit (`073471e`, audit 2026-11-21
  F1).
- A hot rollback journal is classified the way SQLite classifies it: any
  non-zero first byte is hot, so a header torn to 1..7 bytes (or overwritten by
  a foreign file) reaches the rebuild or the `Strict`
  `OpenError::HotJournal` instead of failing later with a raw
  `SQLITE_READONLY_ROLLBACK`; a zero-length or zero-first-byte journal stays
  inert. The eight-byte magic was a subset of SQLite's test, which reads one
  byte (`sqlite3.c:63254-63257`) (`073471e`, audit 2026-11-21 F4).
- `build --output notes.db` refuses an existing SQLite database holding tables
  outside the sag2 schema instead of creating the index inside the user's file
  and replacing a same-shaped `metadata` row; the file is left byte-identical.
  Only the writing decisions (`Build`/`Rebuild`) are guarded, a hot journal
  short-circuits the table list (rolling it back is itself a write), and
  `--force` / `IndexOptions::force` accepts the write deliberately (`073471e`,
  audit 2026-11-21 F5).
- A hot rollback journal is recovered instead of surfacing as a read-only pager
  failure. `inspect` reports `<index>-journal` when it starts with SQLite's
  journal magic (a zero-length journal from a clean `TRUNCATE`-mode commit is
  not hot); `RebuildPolicy::OnCorpusChange`/`Always` rebuild and return
  `OpenOutcome.rebuilt = Some(RebuildReason::HotJournal)`, while
  `RebuildPolicy::Strict` and the read-only entry points refuse with
  `OpenError::HotJournal { journal }` rather than a bare
  `SQLITE_READONLY_ROLLBACK` (`a8054f6`). The header test has since been
  widened to SQLite's one-byte rule (the entry above).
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

### Compatibility decisions

This stream added variants to public enums that were not `#[non_exhaustive]`,
which breaks downstream exhaustive matches. The verdict recorded for each type:

| Type | Hazard | Decision |
|---|---|---|
| `QueryError` (`sag2-index`, re-exported by `sag2`) | `Pool` was added in `52d7f22`, a breaking change for every exhaustive match | **Marked `#[non_exhaustive]`.** One deliberate break now instead of one per future variant. No workspace crate outside `sag2-index` matches `QueryError` exhaustively (the `sag2` facade only wraps it with `From`, and `SearchError`/`AsyncError` match on their own variants), so the cost inside the workspace is zero. Counter-evidence: callers who want the compiler to enumerate every failure lose that, and a wildcard arm can silently swallow a new variant — accepted for a pre-1.0, unpublished crate where the alternative is an unpredictable compile break on each release. |
| `OpenError` (`sag2-index`, re-exported by `sag2`) | `HotJournal` was added in `a8054f6`, a breaking change for every exhaustive match, and every future variant would be another | **Marked `#[non_exhaustive]`.** One deliberate break now instead of one per future variant. No workspace crate outside `sag2-index` matches `OpenError` exhaustively (the `sag2` facade only constructs it, and `sag2-cli` handles one rebuild-refusal variant with an `Err(error)` fallback), so the cost inside the workspace is zero. Counter-evidence: callers who want the compiler to enumerate every failure lose that, and a wildcard arm can silently swallow a new variant — accepted for a pre-1.0, unpublished crate where the alternative is an unpredictable compile break on each release. |
| `RebuildReason` | Same hazard, already realised: `HotJournal` was added in `a8054f6` | **Marked `#[non_exhaustive]`.** Its matches are usually `match reason { … }` over a small, closed set of causes; callers that intend to handle every reason must now write the wildcard arm — the one-time cost of every future reason compiling without a downstream edit. No workspace match is exhaustive, so the cost inside the workspace is zero. |
| `ExistingIndex` | Not an enum: a `pub struct` with all-public fields. Adding `hot_journal` (`a8054f6`) breaks a full struct literal, which is the analogous break | **No attribute.** `#[non_exhaustive]` on a struct forbids literal construction *entirely*, a larger break than field addition. `inspect` is the intended producer, the struct derives `Default`, and `ExistingIndex { file_exists: true, ..Default::default() }` keeps compiling across field additions; only a caller spelling every field is affected, and that caller must be updated deliberately. |
