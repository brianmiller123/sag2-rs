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
#   2. Adds one detached worktree per revision under target/bench-ab/wt-<rev>,
#      each with its own CARGO_TARGET_DIR (target/bench-ab/target-<rev>), so the
#      two binaries never overwrite each other. When both revisions are the same
#      the head side gets a `-head` suffix, giving the self-comparison two
#      independent checkouts and processes.
#   3. Copies crates/sag2-bench into each worktree (it does not exist at old
#      revisions) and inserts its workspace member line. The insertion is
#      verified; a silent miss would build the wrong crate.
#   4. Builds both offline in release mode and runs an identical command matrix
#      against each binary.
#   5. Writes target/bench-ab/report.md with base|head|delta|delta%|noise and
#      prints its path. Worktrees are kept; a re-run removes and re-adds them,
#      so the script is idempotent. CARGO_TARGET_DIRs are kept, so a re-run is
#      incremental.
#
# Requires git, cargo and awk. No jq, no python: every intermediate is TSV.
# Exit codes: 2 dirty tree / bad usage, 3 cargo build failed, 4 worktree
# preparation failed, 5 a benchmark command failed.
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

slug() { printf '%s' "$1" | tr -cd 'A-Za-z0-9._-' | cut -c1-40; }
readonly BASE_SLUG=$(slug "$BASE_REV")
# The self-comparison (base == head) needs two independent worktrees and target
# dirs, otherwise the second preparation would move the first one from under
# the run.
head_slug=$(slug "$HEAD_REV")
if [ "$BASE_SLUG" = "$head_slug" ]; then
	head_slug="$head_slug-head"
fi

readonly AB_ROOT="$repo_root/target/bench-ab"
readonly REPORT="$AB_ROOT/report.md"

# ---------------------------------------------------------------------------
# 1. Dirty-tree gate
# ---------------------------------------------------------------------------

# Tracked changes always refuse. Untracked entries are judged by path: only the
# local build/artifact roots are tolerated, because they cannot appear in either
# compared revision and are never read by cargo (the checked-in vendor config
# file is named `.cargo/config.toml]`, so it is inert).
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

mkdir -p "$AB_ROOT"

# ---------------------------------------------------------------------------
# 2. Worktrees, bench-crate copy, workspace member insertion
# ---------------------------------------------------------------------------

# prepare_rev <sha> <slug> -> echoes the worktree path
prepare_rev() {
	local sha=$1 slug_=$2
	local wt="$AB_ROOT/wt-$slug_"
	local tdir="$AB_ROOT/target-$slug_"

	git worktree remove --force "$wt" >/dev/null 2>&1 || true
	rm -rf "$wt"
	git worktree prune
	git worktree add --detach "$wt" "$sha" >/dev/null ||
		{ EXIT_CODE=4 die "git worktree add failed: $wt $sha"; }

	# `cp -a src dst/` nests when dst/src already exists (the head worktree has
	# the committed crate), so remove the destination first.
	rm -rf "$wt/crates/sag2-bench"
	cp -a "$repo_root/crates/sag2-bench" "$wt/crates/" ||
		{ EXIT_CODE=4 die "copying crates/sag2-bench into $wt failed"; }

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

# build_rev <worktree> <slug> -> echoes the binary path
build_rev() {
	local wt=$1 slug_=$2
	local tdir="$AB_ROOT/target-$slug_"
	local log="$AB_ROOT/build-$slug_.log"

	if ! (cd "$wt" && CARGO_TARGET_DIR="$tdir" \
		cargo build --release --offline -p sag2-bench) >"$log" 2>&1; then
		printf 'ab.sh: cargo build failed for %s (CARGO_TARGET_DIR=%s)\n' \
			"$slug_" "$tdir" >&2
		cat "$log" >&2
		exit 3
	fi
	printf '%s\n' "$tdir/release/sag2-bench"
}

printf 'ab.sh: base %s (%s), head %s (%s)\n' \
	"$BASE_REV" "$base_sha" "$HEAD_REV" "$head_sha" >&2

base_wt=$(prepare_rev "$base_sha" "$BASE_SLUG")
head_wt=$(prepare_rev "$head_sha" "$head_slug")
base_bin=$(build_rev "$base_wt" "$BASE_SLUG")
head_bin=$(build_rev "$head_wt" "$head_slug")

# ---------------------------------------------------------------------------
# 3. The command matrix — identical argv for both binaries
# ---------------------------------------------------------------------------
#
# build: one invocation already yields --repeat 3 measured samples (warmup
# dropped), so its noise band comes from the repetitions themselves.
# query: qps is a single aggregate per invocation, so the whole command is run
# AB_QUERY_RUNS times per revision to give qps a spread. Recall is
# deterministic and runs once per revision as a cross-revision sanity check.

readonly AB_QUERY_RUNS=${AB_QUERY_RUNS:-3}

run_cmd() { # <raw-dir> <name> <command...>
	local raw=$1 name=$2
	shift 2
	if ! "$@" >"$raw/$name.tsv" 2>"$raw/$name.err"; then
		printf 'ab.sh: benchmark command failed: %s\n' "$*" >&2
		cat "$raw/$name.err" >&2
		exit 5
	fi
	if [ -s "$raw/$name.err" ]; then
		printf 'ab.sh: note: %s wrote to stderr:\n' "$name" >&2
		sed 's/^/  /' "$raw/$name.err" >&2
	fi
}

run_matrix() { # <bin> <workdir> <flatsdir> <worktree>
	local bin=$1 out=$2 flat=$3
	local wt=$4
	local raw="$out/raw"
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
		"$bin" build --input golden/sources --repeat 3 \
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
	local f
	for f in "$raw"/build-*.tsv; do
		awk -F'\t' '
			NF == 3 && $1 != "metric" && $2 != "warmup" &&
			$2 !~ /^summary_/ && $3 != "-" { print $1 "\t" $3 }
		' "$f" >"$flat/$(basename "${f%.tsv}").flat"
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

base_out="$AB_ROOT/out-$BASE_SLUG"
head_out="$AB_ROOT/out-$head_slug"

printf 'ab.sh: running the command matrix ...\n' >&2
run_matrix "$base_bin" "$base_out" "$base_out/flat" "$base_wt"
run_matrix "$head_bin" "$head_out" "$head_out/flat" "$head_wt"

# ---------------------------------------------------------------------------
# 4. Comparison table
# ---------------------------------------------------------------------------

# compare_table <title> <base-flat> <head-flat> <metric list>
compare_table() {
	local title=$1 base_flat=$2 head_flat=$3 metrics=$4
	printf '\n### %s\n\n' "$title"
	awk -F'\t' -v metrics="$metrics" '
		FNR == NR { b[$1] = (($1 in b) ? b[$1] " " : "") $2; next }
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
		END {
			print "| metric | base | head | delta | delta% | noise |"
			print "|---|---:|---:|---:|---:|---|"
			n = split(metrics, m, " ")
			for (i = 1; i <= n; i++) {
				k = m[i]
				if (!(k in b) || !(k in h)) continue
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
		}
	' "$base_flat" "$head_flat"
}

build_metrics="wall_ms rss_peak_kib index_bytes documents chunks freq_keys"
query_metrics="qps p50_ms p95_ms elapsed_ms retrieval_count expansion_queries judge_candidates"
recall_metrics="R@10/fused R@10/baseline MRR@10/fused MRR@10/baseline"

{
	printf '# sag2-bench A/B report\n\n'
	printf -- '- base: `%s` (%s)\n' "$BASE_REV" "$base_sha"
	printf -- '- head: `%s` (%s)\n' "$HEAD_REV" "$head_sha"
	printf -- '- generated: %s\n' "$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
	printf -- '- host: %s / %s / %s\n' "$(uname -srm)" \
		"$(nproc) cpus" "$(awk -F: '/^model name/ { gsub(/^ +/, "", $2); print $2; exit }' /proc/cpuinfo)"
	printf -- '- toolchain: %s / %s\n' "$(rustc --version)" "$(cargo --version)"
	printf -- '- query repeats: %s outer x `--repeat 3` inner\n' "$AB_QUERY_RUNS"
	printf '\n'
	printf 'delta = head median - base median; delta%% is relative to base.\n'
	printf 'noise = the per-revision min-max range and (max-min)/median as a band.\n'
	printf 'A delta whose magnitude is inside the larger of the two bands is marked `noise`.\n'
	printf '`rss_peak_kib` is a single sample per revision: VmHWM never decreases inside one\n'
	printf 'process, so repeats cannot spread it. Quantify it with a `<rev> <rev>` self-run.\n'
	printf 'Latency and wall-clock are warm-cache only and are not assertions: read them\n'
	printf 'against the band, never against a threshold.\n\n'
	printf '## Command matrix (identical argv for both binaries)\n\n'
	printf '```\n'
	printf 'build  --synthetic docs=2000,words=400,seed=7 --repeat 3 --keep --output OUT/build-synth --format tsv\n'
	printf 'build  --input golden/sources --repeat 3 --output OUT/build-golden --format tsv\n'
	printf 'build  --input crates/sag2-bench/fixtures/corpus --repeat 3 --keep --output OUT/build-fixture --format tsv\n'
	printf 'query  --index OUT/build-fixture/index/index.sqlite --queries fixtures/queries.tsv --max-hops 2 --repeat 3 --format tsv   (x%s)\n' "$AB_QUERY_RUNS"
	printf 'query  --index OUT/build-synth/index/index.sqlite --queries target/bench-ab/queries-synthetic.tsv --max-hops 2 --repeat 3 --format tsv   (x%s)\n' "$AB_QUERY_RUNS"
	printf 'query  --index OUT/build-fixture/index/index.sqlite --queries fixtures/queries.tsv --max-hops 0 --repeat 3 --format tsv   (x%s)\n' "$AB_QUERY_RUNS"
	printf 'recall --index OUT/build-fixture/index/index.sqlite --qrels fixtures/qrels.tsv --k 1,2,5,10 --format tsv\n'
	printf '```\n'

	compare_table 'build --synthetic docs=2000,words=400,seed=7' \
		"$base_out/flat/group-build-synth.flat" "$head_out/flat/group-build-synth.flat" "$build_metrics"
	compare_table 'build --input golden/sources' \
		"$base_out/flat/group-build-golden.flat" "$head_out/flat/group-build-golden.flat" "$build_metrics"
	compare_table 'build --input crates/sag2-bench/fixtures/corpus' \
		"$base_out/flat/group-build-fixture.flat" "$head_out/flat/group-build-fixture.flat" "$build_metrics"
	compare_table 'query --max-hops 2 (synthetic corpus, generated queries)' \
		"$base_out/flat/group-query-synth.flat" "$head_out/flat/group-query-synth.flat" "$query_metrics"
	compare_table 'query --max-hops 2 (fixture corpus)' \
		"$base_out/flat/group-query-expand.flat" "$head_out/flat/group-query-expand.flat" "$query_metrics"
	compare_table 'query --max-hops 0 (single hop)' \
		"$base_out/flat/group-query-single.flat" "$head_out/flat/group-query-single.flat" "$query_metrics"
	compare_table 'recall (deterministic, same index and qrels)' \
		"$base_out/flat/group-recall.flat" "$head_out/flat/group-recall.flat" "$recall_metrics"

	printf '\n## Reproduce\n\n'
	printf '```\nbash crates/sag2-bench/ab.sh %s %s\n```\n' "$BASE_REV" "$HEAD_REV"
	printf '\nRaw TSV per run: `%s` and `%s`.\n' \
		"${base_out#"$repo_root"/}/raw" "${head_out#"$repo_root"/}/raw"
} >"$REPORT"

printf 'ab.sh: report written to %s\n' "$REPORT"
