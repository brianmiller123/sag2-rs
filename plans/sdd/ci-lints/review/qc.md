---
report_kind: qc
reviewer: qc-specialist
reviewer_index: 1
plan_id: "N/A"
verdict: "Approve"
generated_at: "2026-12-04"
---

# Code Review Report

## Reviewer Metadata
- Reviewer: @qc-specialist
- Runtime Agent ID: qc-specialist
- Runtime Model: zai/glm-5.4
- Review Perspective: Architecture coherence and maintainability risk, applied here as a behaviour-preservation review of the lint clean-up and the `pin-project-lite` lockfile bump
- Report Timestamp: 2026-12-04T21:42:01+08:00

## Scope
- Changed scope: `git diff 0f76a5e..d900e78`, 13 files, +159/-122 (ten Rust files in `8fcf6de`; `CHANGELOG.md`, `Cargo.lock`, `THIRD_PARTY.md` in `d900e78`), plus the directly affected interfaces named in the Assignment: callers of `table_at`, `build_inner`, `run_query` and `Corpus::load`, the `IndexOptions` definition, and `Hit::line_column`.
- Reused evidence: none supplied and nothing rerun. The review package's fenced diff is byte-identical to `git diff 0f76a5e..d900e78` (extracted and compared with `cmp`; 591 lines each).
- plan_id: N/A — Feature / scope label: ci-lints
- Review range / Diff basis: merge-base `main` @ `0f76a5e` .. tip `d900e78`
- Working branch (verified): fix/ci-clippy-supply-chain
- Review cwd (verified): /home/pop/AI/code/sag2/sag2-rs.worktrees/ci-lints
- Files reviewed: 13
- Commit range: `8fcf6de`, `d900e78`, identical to the Review range (`git merge-base main HEAD` is `0f76a5e`, `HEAD` is `d900e78`).
- Analysis methods: git-diff, git-show, read, grep, and file reads under `~/.cargo/registry` (sparse-index cache, extracted crate manifest). No build, test, lint or format run; the seat is read-only.
- Deep review: triggered (S1: 281 changed lines / 13 files, S6: four crates — sag2-core, sag2-index, sag2-cli, sag2). Lenses stayed inside the assigned scope.
- Lenses applied: Modularity Lens, Contract Lens, Testing Lens

## Evidence by Assignment Item

**1. `crates/sag2-core/src/chunk.rs` (certified default chunker): no chunk-boundary or text-handling change**

`starts_with` (`chunk.rs:706-713`)
- Old increment: `offset += 1`, executed once per element of `text.chars()`, so it counted Unicode scalar values. Neither the old nor the new function contains `len_utf8()`.
- New increment: `chars().enumerate()`, which also advances by exactly one per element of the same `text.chars()` iterator.
- Consumption: `offset` is read only as the addend in `characters.get(at + offset)`, where `characters: &[char]` is a char-indexed slice and `at` is a char offset. Both forms evaluate the same sequence `at + 0, at + 1, ...` and return `false` at the same first mismatch; `offset` is never read after the loop, and an empty `text` returns `true` in both.
- The three call sites (`chunk.rs:614`, `:616`, `:618`) pass the literals `"$$"`, `"\\["`, `"\\begin{"`, so char count and byte count coincide there as well.

`starts_with_ascii_case` (`chunk.rs:1283-1293`)
- Counter: the same change as above; `offset` is consumed only in `characters.get(at + offset)` (`:1285`).
- Operand types: `actual: char`, bound at `:1285` by `let Some(&actual) = characters.get(..)` on `&[char]`; `expected: char` from `text.chars()`. The new call at `:1288` is the inherent `char::eq_ignore_ascii_case(&self, other: &char) -> bool`, which std documents as exactly `to_ascii_lowercase() == to_ascii_lowercase()`. That is the expression the old line negated (`actual.to_ascii_lowercase() != expected.to_ascii_lowercase()`).
- Non-ASCII input: `char::to_ascii_lowercase` returns a non-ASCII char unchanged, so the old line compared the raw chars whenever either side was non-ASCII, and the std method does the same. All four ASCII/non-ASCII pairings give the same result, and for ASCII the lowercase mapping is identical on both sides. Callers pass only ASCII literals (`"data:"` at `:1152`, `"<svg"` at `:1163`, `"</svg>"` through `find_ascii_case` at `:1168` and `:1298`), so only `actual` can be non-ASCII.

`table_at` returning `TableMatch` (`chunk.rs:561-596`, caller `:529-540`)
- Old return type `Option<(usize, (usize, usize), Vec<(usize, usize>)>` with the value `Some((last, (lines[index].0, lines[index + 1].0), rows))`, bound by the caller as `(end_line, header, rows)`.
- New return type `Option<TableMatch>` with `end_line: usize`, `header: (usize, usize)`, `rows: Vec<(usize, usize)>`, and the value `Some(TableMatch { end_line: last, header: (lines[index].0, lines[index + 1].0), rows })`.
- Caller mapping: `end_line: table.end_line`, `end: lines[table.end_line].1`, `header: table.header`, `rows: table.rows`, `index = table.end_line + 1`. Each field lands in the role its tuple position had, and the three field types are distinct, so no same-type swap is possible.
- `table_at` has one caller (grep), `TableMatch` is private, and the downstream consumer `Special::Table { start, end, header, rows, .. }` (`:307-319`) binds by name and is unchanged. The struct sits above the doc comment, so the comment stays on `table_at` and is still accurate.

**2. `crates/sag2-index/src/build.rs`, `retrieve.rs`, `pool.rs`**

`BuildContext` (`build.rs:590-594`; callers `:506-517` and `:576-587`; consumer `build_inner` `:598-610`)
- Both call sites use field-init shorthand (`BuildContext { options, versions, dictionary }`) and `build_inner` destructures by name, so the mapping is by field name, not by position. The field types `&IndexOptions`, `&RuntimeVersions`, `Option<&DictionaryAnalysis>` equal the three former parameter types, and the callers' parameters (`:501-503`, `:571-573`) are unchanged. `control` and the `tolerate` booleans (`false` in `build_with`, `true` in `build_tolerant_with`) are still positional and untouched.
- `build_inner` has exactly two callers (grep) and `BuildContext` is private. The public `build`, `build_with`, `build_tolerant`, `build_tolerant_with` signatures are unchanged (`:465-588`).

`QueryBindings` (`retrieve.rs:669-676`), `run_query` (`retrieve.rs:683`), three callers at `pool.rs:733-744`, `:746-757`, `:782-793`

| Caller statement | Old positional arguments `stats, query, excluded_json, limit, subset, scope` | New `QueryBindings` fields |
|---|---|---|
| `scoped_pruned_sql()` | `stats, &query, excluded_json, limit, Some(&subset), scope_json` | `stats, query: &query, excluded_json, limit, subset: Some(&subset), scope: scope_json` |
| `&pruned_sql()` | `stats, &query, excluded_json, limit, Some(&subset), None` | `stats, query: &query, excluded_json, limit, subset: Some(&subset), scope: None` |
| `scoped_base_sql()` or `BASE_SQL` | `stats, &query, excluded_json, limit, None, scope_json` | `stats, query: &query, excluded_json, limit, subset: None, scope: scope_json` |

- Every argument reaches the parameter with the same name. Local types in `rank` (`pool.rs:704-718`, `:727-731`) are `stats: &[u8]`, `excluded_json: &str`, `limit: usize`, `scope_json: Option<&str>`, `query: String`, `subset: String`, matching the field types.
- Inside `run_query`, `match (bindings.subset, bindings.scope)` (`:690`) reproduces the old `match (subset, scope)`, and the four `params!` orders are unchanged (`:691-718`): `[stats, query, excluded_json, limit]`, then `[stats, query, excluded_json, scope, limit]`, `[stats, query, excluded_json, subset, limit]`, `[stats, query, excluded_json, subset, scope, limit]`. `let limit = sql_limit(bindings.limit)` (`:688`) matches the old `sql_limit(limit)`.
- Those orders match the documented slots in `retrieve.rs` ("Base: `stats, expression, excluded, scope, limit`", "Pruned: `stats, expression, excluded, subset, scope, limit`"), so the SQL parameter indices are unchanged.
- `run_query` has exactly three callers in the workspace (grep), all migrated; the function and the struct are `pub(crate)`.

**3. `crates/sag2-cli/src/search.rs` `line_columns` (`:103-130`)**

- First-wins in both forms. Old: insert only when `!contains_key`, then `get`. New (`:108-127`): `Entry::Occupied(entry) => entry.into_mut()` keeps the existing value, and only `Entry::Vacant` inserts. Neither form ever replaces a present entry.
- Inserted value identical: `Arc::new(characters)`, where `characters` is either `hit.document_text()`'s chars or `opened.source_document(hit.document_id)`'s `.content` chars, with the same `"cannot read the source for document {}: {error}"` mapping.
- Error path identical: the `?` returns before the insert in both. In the new code the `VacantEntry` is dropped without `insert`, so a failed load does not add the key.
- Type flow: `hit.document_id` is `i64` (`retrieve.rs:136`), so `entry` takes it by value; the match yields `&mut Arc<Vec<char>>`, which deref-coerces to the `&[char]` that `Hit::line_column` takes (`retrieve.rs:163`). The only difference is one hash lookup instead of two.

**4. `crates/sag2-cli/src/corpus.rs`**

- The deleted `load(input)` had the body `Self::load_with(input, None)` (removed lines `:92-95`), and `load_with(input: &Path, policy: Option<&WalkPolicy>)` (`:99-101`) is unchanged, so each `Corpus::load_with(&path, None)` is the same call.
- Eight call sites, all inside `mod tests` (`:307-588`): `:407`, `:428`, `:436`, `:442`, `:456`, `:495`, `:518`, `:538`.
- No caller is left. `grep -P 'Corpus::load(?!_)' crates/sag2-cli/` returns nothing in source or docs; production code in that crate uses `Corpus::load_with` and `Corpus::load_skipping` only (`build.rs:265`, `:267`). The remaining `Corpus::load(` hits belong to `crates/sag2-bench`, a different crate's own `Corpus` (`sag2-bench/src/corpus.rs:66`) with a live caller (`sag2-bench/src/main.rs:392`); it is untouched and out of scope.

**5. Other rewrites**

- `crates/sag2-cli/src/build.rs:187` and `crates/sag2-cli/src/update.rs:127`: `options::value` returns `&'a str` (`options.rs:10-15`) and `parse_chunk_profile` takes `spec: &str` (`build.rs:81`), so `&text` was a `&&str` that auto-derefed and `text` is the same value. The parser's unit tests (`build.rs:327-362`) are unchanged.
- `crates/sag2-cli/src/build.rs:279-296`: the literal names all nine `IndexOptions` fields (`chunk_chars`, `index_workers`, `source_dir`, `profile`, `chunk_profile`, `dictionary_dir`, `incremental`, `rebuild`, `force`; definition at `crates/sag2-index/src/open/options.rs:50-135`). `..IndexOptions::default()` therefore contributed no field and had no side effect. A missing field would be a compile error, not a silent default.
- `crates/sag2/src/tools.rs:351-401`: `loop { let Some(start) = find_next(..) else { break; }; body }` became `while let Some(start) = find_next(..) { body }`. The two `continue`s (`:361`, `:366`) run after `at` is advanced and re-evaluate `find_next` in both forms. The two `break 'files` (`:370`, `:375`) target the outer `for` (`:346`) and are unaffected. The inner loop had no label of its own and no other `break`.
- `crates/sag2/tests/tools.rs:297`: `Some(0 + found.matches.len())` became `Some(found.matches.len())`, and `0 + usize` is the identity. The request's `offset` is the default `0` (`GrepRequest::new("needle")` at `:278`), so the assertion still checks the `request.offset + matches.len()` that `tools.rs:403` computes.

**6. `Cargo.lock`, `THIRD_PARTY.md`, `CHANGELOG.md`**

- `Cargo.lock:1168-1171`: the only change is the `pin-project-lite` package, `version = "0.2.17"` to `"0.2.19"` and checksum `a89322df...` to `f120c8d5...`. No other package block differs. `pin-project-lite` is transitive only; no `Cargo.toml` in the workspace names it.
- Registry evidence, from the local sparse-index cache of the machine's configured crates.io replacement (`~/.cargo/registry/index/rsproxy.cn-*/.cache/pi/n-/pin-project-lite`, modified 2026-12-04 21:27): `0.2.19` is `yanked=false`, is the highest published version, and its `cksum` equals the lockfile's `f120c8d5...`; `0.2.17` and `0.2.18` are `yanked=true`. The extracted manifest `pin-project-lite-0.2.19/Cargo.toml` declares `license = "Apache-2.0 OR MIT"`, `repository = "https://github.com/taiki-e/pin-project-lite"` (matching the row at `THIRD_PARTY.md:169`) and `rust-version = "1.37"`, below the workspace MSRV 1.88.
- `THIRD_PARTY.md`: updates the `pin-project-lite` row and adds `sag2-mcp` (`:218`) and `sag2-server` (`:220`) as `0.2.0 | MIT | path | this repository`. Both are workspace members whose manifests inherit `version.workspace` (0.2.0) and `license.workspace` (MIT), and both were already in `Cargo.lock` at `0f76a5e` (`:1711`, `:1727`), so the notice was stale for them. Comparing every `name@version` pair: at `d900e78` the lock's 262 packages and the notice's 262 rows match in both directions; at `0f76a5e` exactly those two were missing. The generator `tools/ci/third_party.py` is not changed in the range.
- `CHANGELOG.md:342` is the last bullet of `## [Unreleased]`, `### Fixed` (`:321`; the next heading is `:344`). Each fact matches the evidence: 0.2.17 to 0.2.19 in `Cargo.lock`; `6dab6e8` is the commit that added `pin-project-lite 0.2.17` to `Cargo.lock` (`git show 6dab6e8 -- Cargo.lock`) and is an ancestor of `main`; `THIRD_PARTY.md` was refreshed; "yanked" is supported by the index cache above; `#ci-lints` is the scope label.

**7. Lint attributes and public API**

- No `allow(` appears on any added line. The only `expect(` additions are the seven pre-existing test lines rewritten in `corpus.rs`.
- The one `pub` item removed is `Corpus::load` in `sag2-cli`, a `[[bin]]`-only crate (`crates/sag2-cli/Cargo.toml:13`, no `lib.rs`), so nothing outside it could call it. The one item added is `pub(crate) struct QueryBindings` with `pub(crate)` fields. `TableMatch`, `table_at`, `BuildContext` and `build_inner` are private.
- `git diff --check 0f76a5e..d900e78` is clean.

## Findings
### 🔴 Critical
None.

### 🟡 Warning
None.

### 🟢 Suggestion
- `CHANGELOG.md:342` is a 134-column single-line bullet, while the other bullets of `### Fixed` wrap at 93 columns or fewer and this is the only top-level bullet over 118 columns in the file -> wrap it like its neighbours, with continuation lines indented two spaces.
  - Verification: diff/read anchor — `awk 'length($0)'` over `CHANGELOG.md:321-343` gives 134 for line 342 and at most 93 for every other line; `grep -cE '^- .{118,}' CHANGELOG.md` gives 1.
  - Expected vs observed: the new entry follows the file's wrap convention vs a single 134-column line.

- No test exercises the one input class where the rewritten comparison in `starts_with_ascii_case` (`chunk.rs:1288`) does anything other than compare two equal chars: a marker that differs from the needle only in ASCII case -> optional and non-blocking: add one mixed-case marker (for example `DATA:` or `<SVG`) to the source of `resource_profile_excludes_data_uris_and_svg_blocks` (`crates/sag2-core/src/chunk.rs:1888`) and assert that it is excluded.
  - Verification: diff/read/grep anchor — a case-insensitive `grep -rInoiE '(data:|<svg|</svg>)'` over `crates/sag2-core`, `crates/sag2/tests`, `crates/sag2-cli` and `golden/` finds only all-lowercase markers; the three resource-profile tests (`chunk.rs:1888`, `:1918`, `:1931`) use `data:` and `<svg`.
  - Expected vs observed: a regression to case-sensitive matching would fail a test vs it would pass the current suite. The gap predates this diff and the rewrite is equivalent (item 1), so this does not gate approval.

### ⚪ Unconfirmed
None.

## Source Trace
- Finding ID: S-001
- Source Type: manual-reasoning
- Source Reference: CHANGELOG.md:342 and :321-343
- Confidence: High

- Finding ID: S-002
- Source Type: deep-lens: Testing Lens
- Source Reference: crates/sag2-core/src/chunk.rs:1288; tests at :1888, :1918, :1931
- Confidence: Medium

## Could not confirm without running code
- That the workspace compiles after the signature changes. This is reasoned from types only: the `&mut Arc<Vec<char>>` to `&[char]` reborrow in `line_columns`, `Some(&subset)` as `Option<&str>` in a struct field, and the single shared `'a` on `BuildContext` and `QueryBindings`.
- That clippy under Rust 1.100.0 is silent at the 13 sites, which is the stated purpose of `8fcf6de`. Each rewrite is the standard fix for its lint; whether the lints are gone is a run-time fact.
- That rustfmt accepts the new layout. `git diff --check` only rules out whitespace errors.
- The implementation of `char::eq_ignore_ascii_case` in the 1.100.0 toolchain. rust-src and the rust-docs source pages are not installed here, so item 1 rests on the documented contract.
- The live crates.io yank flags. They were read from the local index cache, which a mirror refreshed today; crates.io was not queried online.
- That `tools/ci/third_party.py` reproduces the committed file byte for byte. The three changed rows and name/version parity were checked, not the other columns or the tool's ordering.
- That `pin-project-lite` 0.2.19 behaves the same for its dependents (`tokio`, `hyper`, `tower`, `quinn`, `futures-util` and others). The crate's own code was not reviewed.

## Needs PM verification
Runtime checks only the PM can supply; commands are the CI ones from `.github/workflows/ci.yml`.
1. `cargo clippy --workspace --all-targets --locked -- -D warnings` on 1.100.0: the acceptance proof for `8fcf6de`.
2. `cargo clippy -p sag2 --features async --all-targets --locked -- -D warnings` and `cargo clippy -p sag2 --no-default-features --all-targets --locked -- -D warnings` on 1.100.0: `crates/sag2/src/tools.rs` sits in the feature-matrixed crate.
3. `cargo fmt --all --check` on 1.100.0.
4. `cargo build --workspace --locked` on 1.88 (the MSRV job); this also proves that `--locked` accepts the bumped lock.
5. `cargo test --workspace --locked` and `cargo test -p sag2 --features async --locked`. These cover the chunk unit tests for tables, formulas and resources (`chunk.rs:1753`, `:1778`, `:1791`, `:1804`, `:1814`, `:1888`, `:1918`, `:1931`), `crates/sag2-core/tests/chunk_suffixes.rs`, the three `run_query` shapes in the pool and retrieve tests, `crates/sag2/tests/tools.rs::tools_grep_truncates_on_the_character_budget` and the grep pagination tests, and the eight migrated `corpus.rs` tests.
6. The Gate D golden run, `cargo run --locked -p sag2-cli -- verify --gate D --fixtures tokenizer,chunks,index --golden golden/`: the decisive run-time evidence that chunk boundaries are unchanged. Gates A to C cover the rest of the tree.
7. `cargo metadata --locked --all-features` resolves, and `python3 tools/ci/third_party.py` writes output equal to the committed `THIRD_PARTY.md`.

## Summary
| Severity | Count |
|----------|-------|
| 🔴 Critical | 0 |
| 🟡 Warning | 0 |
| 🟢 Suggestion | 2 |
| ⚪ Unconfirmed | 0 |

**Verdict**: Approve — with residuals (two non-blocking suggestions; the run-time checks under "Needs PM verification" are the PM's to supply)
