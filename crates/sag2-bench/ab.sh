#!/usr/bin/env bash
# ab.sh — A/B a committed revision pair with sag2-bench on one machine.
#
#   crates/sag2-bench/ab.sh <base-rev> [head-rev]     # head defaults to HEAD
#
# What it does
#   1. Refuses to run on a dirty tree: a tracked modification would make the
#      measurement compare something other than two committed states. Untracked
#      build artifacts under target/, vendor/ and .cargo/ belong to no revision
#      and only warn.
#   2. Adds one detached worktree per revision under target/bench-ab/wt-<sha12>,
#      each with its own CARGO_TARGET_DIR (target/bench-ab/target-<sha12>), so
#      the two binaries never overwrite each other. When both revisions are the
#      same the head side gets a `-head` suffix, giving the self-comparison two
#      independent checkouts, target dirs and processes.
#   3. Uses each revision's *own* crates/sag2-bench when that revision ships
#      one, and copies the invoking checkout's crate only into a revision that
#      does not. A revision's harness must compile against that revision's
#      library: copying head's harness into base makes the pair unmeasurable as
#      soon as a public API the harness uses changes (a new `IndexOptions` field
#      fails the base build with `E0560`), and it would also measure head's
#      harness against base's library on one side and base's against base's on
#      the other. When the crate is copied, its workspace member line is
#      inserted too. The member line is verified either way; a silent miss would
#      build the wrong crate.
#   4. Builds both offline in release mode and runs an identical command matrix
#      against each binary, with every input path absolute and taken from that
#      revision's own worktree.
#   5. Writes target/bench-ab/<base-sha12>..<head-sha12>/report.md and prints
#      its path.
#
# Evidence is keyed by the *pair*, never by a revision alone. The two sides of
# one comparison live in different directories, so a later run of another pair —
# in particular the `<rev> <rev>` self-comparison, whose base side is the same
# revision as an earlier run's head — cannot delete the raw TSV a finished
# report depends on. Several pairs coexist on disk:
#
#   target/bench-ab/<base12>..<head12>/
#     report.md         the comparison table for this pair
#     base/{raw,flat}   the base side: raw TSV per invocation + flattened groups
#     head/{raw,flat}   the head side, same shape
#
# Worktrees and CARGO_TARGET_DIRs stay keyed by revision, so a re-run is
# incremental; a stale worktree is removed and re-added, so leftover source
# cannot be measured.
#
# Requires git, cargo and awk. No jq, no python: every intermediate is TSV.
# Exit codes: 2 dirty tree / bad usage, 3 cargo build failed, 4 worktree
# preparation failed, 5 a benchmark command failed or its raw output is
# incomplete, 6 a metric had no sample on one side (the report is still written,
# with `MISSING` rows and a `FAILED` marker).
set -euo pipefail

die() {
	printf 'ab.sh: %s\n' "$*" >&2
	exit "${EXIT_CODE:-2}"
}

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$repo_root"

[ $# -ge 1 ] || die "usage: crates/sag2-bench/ab.sh <base-rev> [head-rev]"
readonly BASE_REV=$1
readonly HEAD_REV=${2:-HEAD}

base_sha=$(git rev-parse --verify --quiet "$BASE_REV^{commit}") ||
	die "not a commit: $BASE_REV"
head_sha=$(git rev-parse --verify --quiet "$HEAD_REV^{commit}") ||
	die "not a commit: $HEAD_REV"

# Directory keys are revision SHAs, not the strings the caller typed: two revs
# that slugify alike must not share a worktree or an output directory, and a
# directory key must distinguish every commit.
readonly BASE_KEY=${base_sha:0:12}
readonly HEAD_KEY=${head_sha:0:12}
# The self-comparison (base == head) needs two independent worktrees and target
# dirs, otherwise the second preparation would move the first one from under
# the run.
head_key=$HEAD_KEY
if [ "$BASE_KEY" = "$head_key" ]; then
	head_key="$head_key-head"
fi

readonly AB_ROOT="$repo_root/target/bench-ab"
readonly PAIR="$BASE_KEY..$HEAD_KEY"
readonly PAIR_DIR="$AB_ROOT/$PAIR"
readonly REPORT="$PAIR_DIR/report.md"
readonly REPORT_TMP="$PAIR_DIR/report.md.partial"
readonly BASE_OUT="$PAIR_DIR/base"
readonly HEAD_OUT="$PAIR_DIR/head"

# ---------------------------------------------------------------------------
# 1. Dirty-tree gate
# ---------------------------------------------------------------------------

# Tracked changes always refuse. Untracked entries are judged by path: only the
# local build/artifact roots are tolerated, because they cannot appear in either
# compared revision and are never read by cargo (offline builds resolve from the
# local cargo cache; there is no repo cargo config, and `vendor/` is gitignored).
dirty_report=$(git status --porcelain --untracked-files=normal)
offenders=$(
	printf '%s\n' "$dirty_report" | awk '
		$0 == "" { next }
		substr($0, 1, 2) == "??" {
			path = substr($0, 4)
			if (path ~ /^(target|vendor|\.cargo)\//) next
		}
		{ print }
	'
)
if [ -n "$offenders" ]; then
	printf 'ab.sh: refusing to run on a dirty tree; commit or stash first:\n' >&2
	printf '%s\n' "$offenders" >&2
	exit 2
fi
if [ -n "$dirty_report" ]; then
	printf 'ab.sh: note: ignoring untracked build artifacts (target/, vendor/, .cargo/)\n' >&2
fi

mkdir -p "$PAIR_DIR"

# A report is only something a reader can trust if a failure cannot leave it
# looking complete. Every stage appends to `report.md.partial`; the file is
# renamed to `report.md` only once the last table is in. Any exit before that
# appends a FAILED marker and publishes the partial file, so a mid-run failure
# is visible at the documented path instead of leaving a stale or truncated
# table behind. A previous report for this pair is removed first: its raw TSV is
# about to be replaced.
report_done=0
on_exit() {
	local code=$?
	if [ "$report_done" -ne 1 ]; then
		{
			printf '\n**FAILED**: ab.sh exited with status %s before this report was complete.\n' "$code"
			printf 'Any table above is partial: treat every cell as unverified.\n'
		} >>"$REPORT_TMP" 2>/dev/null || true
		[ -f "$REPORT_TMP" ] && mv -f "$REPORT_TMP" "$REPORT" 2>/dev/null || true
		printf 'ab.sh: report marked FAILED: %s\n' "$REPORT" >&2
	fi
	exit "$code"
}
trap on_exit EXIT

rm -f "$REPORT" "$REPORT_TMP"

# ---------------------------------------------------------------------------
# 2. Worktrees, bench-crate copy, workspace member insertion
# ---------------------------------------------------------------------------

# prepare_rev <sha> <key> -> echoes the worktree path
prepare_rev() {
	local sha=$1 key=$2
	local wt="$AB_ROOT/wt-$key"

	git worktree remove --force "$wt" >/dev/null 2>&1 || true
	rm -rf "$wt"
	git worktree prune
	git worktree add --detach "$wt" "$sha" >/dev/null ||
		{ EXIT_CODE=4 die "git worktree add failed: $wt $sha"; }

	# A revision that ships `crates/sag2-bench` is measured with its own harness:
	# its crate may use public API that only its own library has (`IndexOptions`
	# gained `force` in the L1 commit, which makes head's harness fail the base
	# build with E0560). Copy the invoking checkout's crate only into a revision
	# that does not ship one, and never overwrite a shipped crate.
	if [ -f "$wt/crates/sag2-bench/Cargo.toml" ]; then
		printf 'ab.sh: %s ships crates/sag2-bench; using its own harness\n' \
			"${sha:0:12}" >&2
	else
		# `cp -a src dst/` nests when dst/src already exists, so remove the
		# destination first.
		rm -rf "$wt/crates/sag2-bench"
		cp -a "$repo_root/crates/sag2-bench" "$wt/crates/" ||
			{ EXIT_CODE=4 die "copying crates/sag2-bench into $wt failed"; }
	fi

	if ! grep -q '"crates/sag2-bench"' "$wt/Cargo.toml"; then
		awk '
			done { print; next }
			/^members *= *\[/ { print; print "    \"crates/sag2-bench\","; done = 1; next }
			{ print }
			END { exit done ? 0 : 1 }
		' "$wt/Cargo.toml" >"$wt/Cargo.toml.ab-new" ||
			{ EXIT_CODE=4 die "no multi-line 'members = [' in $wt/Cargo.toml"; }
		mv "$wt/Cargo.toml.ab-new" "$wt/Cargo.toml"
	fi
	# Verify: a member list without the line would silently build another crate.
	grep -q '"crates/sag2-bench"' "$wt/Cargo.toml" ||
		{ EXIT_CODE=4 die "workspace member insertion did not happen in $wt/Cargo.toml"; }

	printf '%s\n' "$wt"
}

# build_rev <worktree> <key> -> echoes the binary path
build_rev() {
	local wt=$1 key=$2
	local tdir="$AB_ROOT/target-$key"
	local log="$AB_ROOT/build-$key.log"

	if ! (cd "$wt" && CARGO_TARGET_DIR="$tdir" \
		cargo build --release --offline -p sag2-bench) >"$log" 2>&1; then
		printf 'ab.sh: cargo build failed for %s (CARGO_TARGET_DIR=%s)\n' \
			"$key" "$tdir" >&2
		cat "$log" >&2
		exit 3
	fi
	printf '%s\n' "$tdir/release/sag2-bench"
}

printf 'ab.sh: base %s (%s), head %s (%s)\n' \
	"$BASE_REV" "$base_sha" "$HEAD_REV" "$head_sha" >&2
printf 'ab.sh: pair directory %s\n' "${PAIR_DIR#"$repo_root"/}" >&2

base_wt=$(prepare_rev "$base_sha" "$BASE_KEY")
head_wt=$(prepare_rev "$head_sha" "$head_key")
base_bin=$(build_rev "$base_wt" "$BASE_KEY")
head_bin=$(build_rev "$head_wt" "$head_key")

# ---------------------------------------------------------------------------
# 3. The command matrix — identical argv for both binaries
# ---------------------------------------------------------------------------
#
# build: `--repeat 3` is one warmup build plus two measured builds (the tool
# excludes repeat 0 from its summary), so its noise band comes from those two
# samples.
# query: `--repeat 3` is one discarded warmup pass over the query set plus three
# timed passes, so each query already has three samples; qps is a single
# aggregate per invocation, so the whole command is run AB_QUERY_RUNS times per
# revision to give it a spread. Recall is deterministic and runs once per
# revision as a cross-revision sanity check.
#
# Every input path handed to the binary is absolute and comes from that
# revision's own worktree: a relative `golden/sources` would silently be read
# from the invoking checkout, which is a different tree whenever the pair moves
# the corpus.

readonly AB_QUERY_RUNS=${AB_QUERY_RUNS:-3}

run_cmd() { # <raw-dir> <name> <command...>
	local raw=$1 name=$2
	shift 2
	if ! "$@" >"$raw/$name.tsv" 2>"$raw/$name.err"; then
		printf 'ab.sh: benchmark command failed: %s\n' "$*" >&2
		cat "$raw/$name.err" >&2
		exit 5
	fi
	# `build` writes `index:` and `DETERMINISM:` to stderr by design; anything
	# else is a surprise worth printing, so a real warning is not buried under
	# the routine lines.
	local unexpected
	unexpected=$(grep -v -E '^(index: |DETERMINISM: )' "$raw/$name.err" || true)
	if [ -n "$unexpected" ]; then
		printf 'ab.sh: note: %s wrote unexpected stderr:\n' "$name" >&2
		printf '%s\n' "$unexpected" | sed 's/^/  /' >&2
	fi
}

run_matrix() { # <bin> <side-out-dir> <worktree>
	local bin=$1 out=$2 wt=$3
	local raw="$out/raw"
	local flat="$out/flat"
	local fixtures="$wt/crates/sag2-bench/fixtures"

	rm -rf "$out"
	mkdir -p "$raw" "$flat"

	# The synthetic corpus draws from a fixed generated vocabulary
	# (consonant-vowel-consonant over 20 onsets x 5 vowels x 20 codas, plus ten
	# CJK words), so a corpus-independent query set is derivable: these terms
	# each occur hundreds of times in 2000 x 400.  Writing it here rather than
	# adding a repository fixture keeps the synthetic workload and its generator
	# in one place.
	local synth_queries="$AB_ROOT/queries-synthetic.tsv"
	cat >"$synth_queries" <<'EOF'
# qid<TAB>query — derived from the sag2-bench synthetic vocabulary.
s-a	bab
s-b	bab bac
s-c	bac bad baf
s-d	xex
s-e	zuz
s-f	kaz
s-g	检索
s-h	检索 索引
EOF

	run_cmd "$raw" build-synth \
		"$bin" build --synthetic docs=2000,words=400,seed=7 --repeat 3 \
		--keep --output "$out/build-synth" --format tsv
	run_cmd "$raw" build-golden \
		"$bin" build --input "$wt/golden/sources" --repeat 3 \
		--output "$out/build-golden" --format tsv
	run_cmd "$raw" build-fixture \
		"$bin" build --input "$fixtures/corpus" --repeat 3 \
		--keep --output "$out/build-fixture" --format tsv

	local i
	for ((i = 1; i <= AB_QUERY_RUNS; i++)); do
		run_cmd "$raw" "query-synth-expand-$i" \
			"$bin" query --index "$out/build-synth/index/index.sqlite" \
			--queries "$synth_queries" --max-hops 2 --repeat 3 --format tsv
		run_cmd "$raw" "query-expand-$i" \
			"$bin" query --index "$out/build-fixture/index/index.sqlite" \
			--queries "$fixtures/queries.tsv" --max-hops 2 --repeat 3 --format tsv
		run_cmd "$raw" "query-single-$i" \
			"$bin" query --index "$out/build-fixture/index/index.sqlite" \
			--queries "$fixtures/queries.tsv" --max-hops 0 --repeat 3 --format tsv
	done

	run_cmd "$raw" recall-fixture \
		"$bin" recall --index "$out/build-fixture/index/index.sqlite" \
		--qrels "$fixtures/qrels.tsv" --k 1,2,5,10 --format tsv

	# --- normalise: metric<TAB>value, warmups dropped ----------------------
	#
	# A build TSV also names the inputs that produced its numbers: the effective
	# `index_workers` and `--repeat`.  They follow the measurements into the
	# flat so `compare_table` can print them beside the build rows.  Without
	# them a pair that straddles a change to the default worker count shows a
	# large `wall_ms`/`rss_peak_kib` delta with nothing saying why.  A build
	# group holds exactly one invocation, so each count is a single value.
	local f name
	for f in "$raw"/build-*.tsv; do
		name=$(basename "${f%.tsv}")
		{
			awk -F'\t' '
				NF == 3 && $1 != "metric" && $2 != "warmup" &&
				$2 !~ /^summary_/ && $3 != "-" { print $1 "\t" $3 }
			' "$f"
			awk -F': ' '
				/^# index_workers: / { print "index_workers\t" $2 }
				/^# repeat: / { print "repeat\t" $2 }
			' "$f"
		} >"$flat/$name.flat"
	done
	for f in "$raw"/query-*.tsv; do
		awk -F'\t' '
			/^# qps: / { print "qps\t" substr($0, 8); next }
			$1 == "qid" { for (i = 1; i <= NF; i++) col[$i] = i; next }
			$1 == "mean" {
				print "p50_ms\t" $col["p50_ms"]
				print "p95_ms\t" $col["p95_ms"]
				print "elapsed_ms\t" $col["elapsed_ms"]
				print "retrieval_count\t" $col["retrieval_count"]
				print "expansion_queries\t" $col["expansion_queries"]
				print "judge_candidates\t" $col["judge_candidates"]
			}
		' "$f" >"$flat/$(basename "${f%.tsv}").flat"
	done
	awk -F'\t' '
		$1 == "total" {
			print "R@10/" $2 "\t" $7
			print "MRR@10/" $2 "\t" $8
		}
	' "$raw/recall-fixture.tsv" >"$flat/recall-fixture.flat"

	# --- group the per-run flats ------------------------------------------
	cat "$flat/build-synth.flat" >"$flat/group-build-synth.flat"
	cat "$flat/build-golden.flat" >"$flat/group-build-golden.flat"
	cat "$flat/build-fixture.flat" >"$flat/group-build-fixture.flat"
	cat "$flat"/query-synth-expand-*.flat >"$flat/group-query-synth.flat"
	cat "$flat"/query-expand-*.flat >"$flat/group-query-expand.flat"
	cat "$flat"/query-single-*.flat >"$flat/group-query-single.flat"
	cat "$flat/recall-fixture.flat" >"$flat/group-recall.flat"
}

# verify_raw <side-out-dir> <side-label>
#
# The comparison table reports a metric that no side produced as MISSING, but a
# workload that produced no files at all must not reach it: name the file here
# and stop, rather than printing a table over an empty group.
verify_raw() {
	local out=$1 side=$2 f i
	for f in build-synth build-golden build-fixture recall-fixture; do
		[ -s "$out/raw/$f.tsv" ] ||
			{
				printf 'ab.sh: %s side produced no %s.tsv\n' "$side" "$f" >&2
				exit 5
			}
	done
	for ((i = 1; i <= AB_QUERY_RUNS; i++)); do
		for f in query-synth-expand query-expand query-single; do
			[ -s "$out/raw/$f-$i.tsv" ] ||
				{
					printf 'ab.sh: %s side produced no %s-%s.tsv (AB_QUERY_RUNS=%s)\n' \
						"$side" "$f" "$i" "$AB_QUERY_RUNS" >&2
					exit 5
				}
		done
	done
	# A query TSV without a `mean` row (an empty query set) flattens to nothing
	# and would disappear from the table.
	for f in "$out"/raw/query-*.tsv; do
		awk -F'\t' '$1 == "mean" { found = 1 } END { exit !found }' "$f" ||
			{
				printf 'ab.sh: %s side: %s has no mean row\n' "$side" "${f##*/}" >&2
				exit 5
			}
	done
}

printf 'ab.sh: running the command matrix ...\n' >&2
run_matrix "$base_bin" "$BASE_OUT" "$base_wt"
verify_raw "$BASE_OUT" base
run_matrix "$head_bin" "$HEAD_OUT" "$head_wt"
verify_raw "$HEAD_OUT" head

# ---------------------------------------------------------------------------
# 4. Comparison table
# ---------------------------------------------------------------------------

# compare_table <title> <base-flat> <head-flat> <metric list>
#
# A metric that either side never produced is printed as a MISSING row and the
# table exits 6: a metric that silently disappears reads as "no difference".
#
# A build flat also carries the invocation's `index_workers` and `repeat`
# (normalised in `run_matrix`).  They are printed above the table as inputs,
# not as rows with a delta: a pair whose sides resolve a different default
# worker count shows a multi-fold `wall_ms` delta, and the counts beside it are
# what make that delta interpretable.
compare_table() {
	local title=$1 base_flat=$2 head_flat=$3 metrics=$4
	printf '\n### %s\n\n' "$title"
	# Dispatch on the file name, not `FNR == NR`: an empty base flat would make
	# the first head record look like a base record.
	awk -F'\t' -v metrics="$metrics" '
		FILENAME == ARGV[1] { b[$1] = (($1 in b) ? b[$1] " " : "") $2; next }
		{ h[$1] = (($1 in h) ? h[$1] " " : "") $2 }
		function fmt(v,   a) {
			if (v == int(v)) return sprintf("%.0f", v)
			a = (v < 0) ? -v : v
			if (a >= 1000) return sprintf("%.0f", v)
			if (a >= 10) return sprintf("%.2f", v)
			if (a >= 1) return sprintf("%.3f", v)
			return sprintf("%.4g", v)
		}
		function calc(s,   n, i, j, tmp, vals) {
			n = split(s, vals, " ")
			if (n == 0) { N = 0; return }
			for (i = 1; i <= n; i++)
				for (j = i + 1; j <= n; j++)
					if (vals[j] + 0 < vals[i] + 0) { tmp = vals[i]; vals[i] = vals[j]; vals[j] = tmp }
			N = n; LO = vals[1] + 0; HI = vals[n] + 0
			MED = (n % 2) ? vals[(n + 1) / 2] + 0 : (vals[n / 2] + vals[n / 2 + 1]) / 2
			SP = (MED > 0) ? (HI - LO) / MED * 100 : 0
		}
		function list(s,   vals, n, i, j, dup, out) {
			# The accumulation above leaves the first value preceded by a
			# space.  A build group normally holds one invocation; should a
			# second one be flattened in, report the distinct counts as a
			# comma list rather than an ambiguous "8 4".
			sub(/^ +/, "", s)
			n = split(s, vals, " ")
			out = ""
			for (i = 1; i <= n; i++) {
				dup = 0
				for (j = 1; j < i; j++) if (vals[j] == vals[i]) dup = 1
				if (!dup) out = (out == "") ? vals[i] : out ", " vals[i]
			}
			return out
		}
		END {
			# The effective worker count is an input, not a measurement: it is
			# printed above the table rather than as a row with a meaningless
			# delta.  A pair that straddles a default change reads its build
			# delta against these two counts.
			if (("index_workers" in b) || ("index_workers" in h)) {
				printf "`index_workers`: base **%s**, head **%s**; `--repeat` %s / %s — each row below is the median of the measured builds (the warmup is excluded).\n\n", \
					(("index_workers" in b) ? list(b["index_workers"]) : "?"), \
					(("index_workers" in h) ? list(h["index_workers"]) : "?"), \
					(("repeat" in b) ? list(b["repeat"]) : "?"), \
					(("repeat" in h) ? list(h["repeat"]) : "?")
			}
			print "| metric | base | head | delta | delta% | noise |"
			print "|---|---:|---:|---:|---:|---|"
			n = split(metrics, m, " ")
			missing = 0
			for (i = 1; i <= n; i++) {
				k = m[i]
				if (!(k in b) || !(k in h)) {
					side = (!(k in b) && !(k in h)) ? "both sides" : ((k in b) ? "head" : "base")
					printf "| %s | - | - | - | - | **MISSING** on %s — no sample |\n", k, side
					missing++
					continue
				}
				calc(b[k]); bmed = MED; blo = LO; bhi = HI; bsp = SP; bn = N
				calc(h[k]); hmed = MED; hlo = LO; hhi = HI; hsp = SP; hn = N
				delta = hmed - bmed
				pct = (bmed != 0) ? delta / bmed * 100 : 0
				pctxt = (bmed != 0) ? sprintf("%+.1f%%", pct) : "-"
				if (k == "rss_peak_kib") {
					# VmHWM never decreases, so repeats inside one process cannot
					# spread: the band is unmeasurable here and comes only from the
					# cross-process self-comparison.
					printf "| %s | %s | %s | %s | %s | single sample (VmHWM is monotone in-process) |\n", \
						k, fmt(bmed), fmt(hmed), fmt(delta), pctxt
					continue
				}
				band = (bsp > hsp) ? bsp : hsp
				mark = (band > 0 && pct <= band && pct >= -band) ? " (noise)" : ""
				pctxt = (bmed != 0) ? sprintf("%+.1f%%", pct) mark : "-"
				printf "| %s | %s | %s | %s | %s | b:%s–%s h:%s–%s (%.1f%%) |\n", \
					k, fmt(bmed), fmt(hmed), fmt(delta), pctxt, \
					fmt(blo), fmt(bhi), fmt(hlo), fmt(hhi), band
			}
			if (missing) {
				printf "\n**FAILED**: %d of %d metrics had no sample on at least one side.\n", missing, n
				exit 6
			}
		}
	' "$base_flat" "$head_flat"
}

build_metrics="wall_ms rss_peak_kib index_bytes documents chunks freq_keys"
query_metrics="qps p50_ms p95_ms elapsed_ms retrieval_count expansion_queries judge_candidates"
recall_metrics="R@10/fused R@10/baseline MRR@10/fused MRR@10/baseline"

report_header() {
	printf '# sag2-bench A/B report\n\n'
	printf -- '- base: `%s` (%s)\n' "$BASE_REV" "$base_sha"
	printf -- '- head: `%s` (%s)\n' "$HEAD_REV" "$head_sha"
	printf -- '- pair: `%s` — this report, and the raw TSV it reads, live in `%s`\n' \
		"$PAIR" "${PAIR_DIR#"$repo_root"/}"
	printf -- '- generated: %s\n' "$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
	printf -- '- host: %s / %s / %s\n' "$(uname -srm)" \
		"$(nproc) cpus" "$(awk -F: '/^model name/ { gsub(/^ +/, "", $2); print $2; exit }' /proc/cpuinfo)"
	printf -- '- toolchain: %s / %s\n' "$(rustc --version)" "$(cargo --version)"
	printf -- '- build samples: `--repeat 3` = one warmup build + 2 measured builds per invocation\n'
	printf -- '- `index_workers` above a build table is the count that side resolved: the matrix\n'
	printf -- '  pins no worker count, so it follows the default of that revision\n'
	printf -- '- query samples: %s invocations x `--repeat 3` = one warmup pass + 3 measured passes each\n' \
		"$AB_QUERY_RUNS"
	printf '\n'
	printf 'delta = head median - base median; delta%% is relative to base.\n'
	printf 'noise = the per-revision min-max range and (max-min)/median as a band.\n'
	printf 'A delta whose magnitude is inside the larger of the two bands is marked `noise`.\n'
	printf 'A metric with no sample on one side is a `MISSING` row and fails the run.\n'
	printf '`rss_peak_kib` is a single sample per revision: VmHWM never decreases inside one\n'
	printf 'process, so repeats cannot spread it. Quantify it with a `<rev> <rev>` self-run.\n'
	printf 'Latency and wall-clock are warm-cache only and are not assertions: read them\n'
	printf 'against the band, never against a threshold.\n\n'
	printf '## Command matrix (identical argv for both binaries)\n\n'
	printf '`WT` is that revision'"'"'s own worktree; every input path is absolute and comes\n'
	printf 'from the revision being measured, never from the invoking checkout.\n\n'
	printf '```\n'
	printf 'build  --synthetic docs=2000,words=400,seed=7 --repeat 3 --keep --output OUT/build-synth --format tsv\n'
	printf 'build  --input WT/golden/sources --repeat 3 --output OUT/build-golden --format tsv\n'
	printf 'build  --input WT/crates/sag2-bench/fixtures/corpus --repeat 3 --keep --output OUT/build-fixture --format tsv\n'
	printf 'query  --index OUT/build-fixture/index/index.sqlite --queries WT/crates/sag2-bench/fixtures/queries.tsv --max-hops 2 --repeat 3 --format tsv   (x%s)\n' "$AB_QUERY_RUNS"
	printf 'query  --index OUT/build-synth/index/index.sqlite --queries target/bench-ab/queries-synthetic.tsv --max-hops 2 --repeat 3 --format tsv   (x%s)\n' "$AB_QUERY_RUNS"
	printf 'query  --index OUT/build-fixture/index/index.sqlite --queries WT/crates/sag2-bench/fixtures/queries.tsv --max-hops 0 --repeat 3 --format tsv   (x%s)\n' "$AB_QUERY_RUNS"
	printf 'recall --index OUT/build-fixture/index/index.sqlite --qrels WT/crates/sag2-bench/fixtures/qrels.tsv --k 1,2,5,10 --format tsv\n'
	printf '```\n'
}

report_footer() {
	printf '\n## Reproduce\n\n'
	printf '```\nbash crates/sag2-bench/ab.sh %s %s\n```\n' "$BASE_REV" "$HEAD_REV"
	printf '\nRaw TSV per invocation lives beside this report: `%s/raw/` (base), `%s/raw/` (head).\n' \
		"${BASE_OUT#"$repo_root"/}" "${HEAD_OUT#"$repo_root"/}"
	printf 'A different revision pair writes a different `%s/<base12>..<head12>/` directory,\n' \
		"${AB_ROOT#"$repo_root"/}"
	printf 'so re-running another pair never deletes this evidence.\n'
}

# Run one report stage into the partial file. A stage that fails leaves the
# marker to the exit trap; a MISSING-metric table keeps its own exit code.
append_report() {
	local code=0
	"$@" >>"$REPORT_TMP" || code=$?
	if [ "$code" -ne 0 ]; then
		printf 'ab.sh: report stage failed (status %s): %s\n' "$code" "$*" >&2
		[ "$code" -eq 6 ] || code=5
		exit "$code"
	fi
}

: >"$REPORT_TMP"

append_report report_header
append_report compare_table 'build --synthetic docs=2000,words=400,seed=7' \
	"$BASE_OUT/flat/group-build-synth.flat" "$HEAD_OUT/flat/group-build-synth.flat" "$build_metrics"
append_report compare_table 'build --input golden/sources' \
	"$BASE_OUT/flat/group-build-golden.flat" "$HEAD_OUT/flat/group-build-golden.flat" "$build_metrics"
append_report compare_table 'build --input crates/sag2-bench/fixtures/corpus' \
	"$BASE_OUT/flat/group-build-fixture.flat" "$HEAD_OUT/flat/group-build-fixture.flat" "$build_metrics"
append_report compare_table 'query --max-hops 2 (synthetic corpus, generated queries)' \
	"$BASE_OUT/flat/group-query-synth.flat" "$HEAD_OUT/flat/group-query-synth.flat" "$query_metrics"
append_report compare_table 'query --max-hops 2 (fixture corpus)' \
	"$BASE_OUT/flat/group-query-expand.flat" "$HEAD_OUT/flat/group-query-expand.flat" "$query_metrics"
append_report compare_table 'query --max-hops 0 (single hop)' \
	"$BASE_OUT/flat/group-query-single.flat" "$HEAD_OUT/flat/group-query-single.flat" "$query_metrics"
append_report compare_table 'recall (deterministic: same corpus and qrels, one index per revision)' \
	"$BASE_OUT/flat/group-recall.flat" "$HEAD_OUT/flat/group-recall.flat" "$recall_metrics"
append_report report_footer

mv -f "$REPORT_TMP" "$REPORT"
report_done=1
printf 'ab.sh: report written to %s\n' "$REPORT"
