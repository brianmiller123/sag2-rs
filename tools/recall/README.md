# PUD recall harness

`pud.py` turns UD treebank test files into a deterministic corpus and qrels,
drives `sag2-bench build`/`recall`/`query`, and prints retrieval-only R@1/R@5/
R@10 + MRR@10 per language. It is the measurement prerequisite for the B2-c/d/e
recall work, not an intervention: it changes no product code and no index.

The protocol is the one in `SAG2-多语言召回优化调研.md` §4/附录:

1. the first 400 sentences of each test file become one document each; the
   document text is the conllu `# text` value;
2. 120 content-word forms (UPOS in `NOUN/PROPN/VERB/ADJ/ADV`, at least four
   characters) are sampled from those documents with a fixed seed, without
   repeats;
3. a document is relevant when any of its tokens carries the query form's
   lemma, both sides `str.lower()`-ed, so one lemma covers every inflection
   (`Москва`/`Москве`) and one form covers every document it occurs in;
4. R@k/MRR come from the **retrieval-only** ranking.

## Two details that decide the numbers

**`document_id` is 1-based.** `sag2-index` writes `document_id = corpus
position + 1` (`crates/sag2-index/src/build.rs`), and `sag2-bench recall
--match docid` keys qrels by that value. The first corpus row is id 1. A
0-based qrels file silently scores the wrong documents.

**The judge does not enter the metric.** `sag2-bench recall` scores two lists:
`baseline` is hop-0 BM25 before `RankJudge` runs, `fused` is after `RankJudge`
and the DPP reorder. `pud.py` reads only `baseline`. The table's last column
(`fused R@5`) is a diagnostic, not a reported metric. `recall` hardcodes
`RankJudge`, which scores candidate *i* of *n* as `1 - i/n` and so preserves
BM25 order, and `rank_dpp` permutes only the top 10. The `fused` and
`baseline` rows therefore rank the same top-10 **set**: fused R@10 is always
identical to baseline R@10 and can never expose the judge/DPP effect. The two
rows can differ only at a cutoff that splits the permuted head. The committed
fixture `fixtures/fused-diagnostic/` (20 documents, query `alpha`, qrels ids
`3,5,7,9,11`) demonstrates the difference: `baseline` R@5 = 0.4, `fused` R@5
= 0.2, and R@10 = 0.8 in both rows.
`test_fused_diagnostic_diverges_at_r5` pins those values. Reporting the `fused`
row as recall would therefore be wrong at every cutoff, not just R@10.

## Data

`data.lock` lists the 13 treebanks: the 11 PUD languages (`en de fr pl zh ja ko
ru ar th hi`), plus `UD_Vietnamese-VTB` and `UD_Greek-GDT`. Every entry is
currently `pin: "missing"` with `sha256: null`; the official files are not on
this machine and no digest was invented. **The tool fails closed on it**: a
missing file, an unpinned digest, a digest mismatch, or fewer than 400
`# sent_id` lines gives exit 3 and names the treebank, expected file name,
digest state and upstream URL. A nonexistent `--data` directory produces the
same per-entry report as an empty one (every expected file and URL, exit 3),
and an unreadable or non-UTF-8 file is a data failure that names the file —
never a traceback or exit 1.

Put the 13 files in one directory:

```
<data>/en_pud-ud-test.conllu
<data>/de_pud-ud-test.conllu
...
<data>/{el_gdt,vi_vtb}-ud-test.conllu
```

Download them from the URLs in `data.lock` (UD release `r2.12`), verify each
download against the release, then pin it:

```sh
sha256sum en_pud-ud-test.conllu
# data.lock, entry "en": "sha256": "<digest>", "pin": "pinned"
```

Pin only digests you obtained from the authenticated download. A wrong pinned
digest is a hard failure, not a fallback.

## Usage

```sh
cargo build -p sag2-bench
python3 tools/recall/pud.py --data /path/to/ud --out /tmp/pud-r1
```

Options: `--bench <path>` (default `$SAG2_BENCH`, then `target/debug`, then
`target/release`), `--seed` (default `20261121`), `--docs` (400), `--queries`
(120), `--langs en,de,...` (default: every lock entry), `--allow-fewer-queries`
(non-protocol smoke runs only). By default a language with fewer eligible
content forms than `--queries` is refused with exit 3 and the counts, because
a silently smaller query set would break cross-language comparability;
`--allow-fewer-queries` is the explicit opt-in and is recorded in
`provenance.json` under `protocol.allow_fewer_queries`.

Outputs, all deterministic except the printed latency:

```
<out>/corpus/<lang>.jsonl     one JSON row per sentence (title `<lang>-<row:04d>`)
<out>/qrels/<lang>.tsv        qid, query, document_id list, lang
<out>/queries/<lang>.tsv      qid, query
<out>/provenance.json         conllu/corpus/qrels digests, row counts, protocol
<out>/build/<lang>/index/     per-language sag2 index (`--keep`, one worker)
```

The printed table is retrieval-only; the `macro` row is the unweighted mean of
the language rows. Latency is measured by `sag2-bench query --repeat 1` (one
discarded warmup plus one measured pass) and lives only in the printed table,
so it cannot break byte-identical generation.

## Self-test

```sh
python3 tools/recall/test_pud.py
```

No binary is needed for generation/verification/idempotency tests. The four
end-to-end tests — the hand-computed fixture, the 400-document protocol-scale
run, the three-language table, and the fused-diagnostic fixture — are skipped
unless `sag2-bench` is built. The tests cover:

* byte-exact corpus/qrels/queries for a three-language, twelve-sentence
  fixture (including `Москва`/`Москве` sharing a lemma and `ship`/`ships`
  spanning documents);
* a hand-computed R@1/R@5/R@10/MRR@10 fixture: equal-length documents with
  `alpha` at tf 5/4/3 and `zulu` at tf 10/7/6/5, giving R@10 = (1 + 10/12) / 2;
* the committed `fixtures/fused-diagnostic/` fixture: `baseline` R@5 0.4 vs
  `fused` R@5 0.2, while R@10 is 0.8 in both rows;
* fail-closed verification: missing files, a nonexistent data directory (the
  same per-entry report as an empty one), unpinned digests, a digest mismatch,
  399 sentences, an unreadable file, invalid UTF-8, and the CLI's exit 3;
* fewer eligible query forms than `--queries` fails closed by default; the
  explicit `--allow-fewer-queries` path is tested too;
* idempotency: two generations are byte-identical and provenance records the
  digests and row counts;
* the metric reader takes `baseline` and never `fused`;
* the 120-query cap, its uniqueness and its determinism;
* a SYNTHETIC three-language end-to-end table.

Synthetic fixtures validate the harness only. Their numbers must never be
reported as multilingual recall; the report labels them `SYNTHETIC`.

## Comparability

The research §4 one-off script existed only in `/tmp` and is gone, so this
harness is a reimplementation, not a replay. The sampler (sorted eligible
forms, then a deterministic Fisher–Yates shuffle driven by
`random.Random(seed).getrandbits`), the UPOS and four-character filter, and the
ranking path (`sag_bm25` with per-column weights `2,2,1` over
title/heading/body, and a document-length `D` that includes title and heading
tokens) are all documented here, but they are this tool's choices, not the
research script's code. **Absolute R@k can differ from the research §4 table
by an unbounded amount; no "slightly" bound is claimed.**

What *is* comparable is relative movement: with the same corpus, the same
`--seed`, the same `--docs`/`--queries` and the same harness commit, before and
after intervention runs share their query set, index path and 1-based document
ids, so their R@10 — always read from the pre-judge `baseline` row — is
directly comparable. Absolute values must not be presented as a reproduction
of the lost research table.

## Non-goals

No R intervention, profile/dictionary changes or `ml-N` version numbers. No
redistribution of UD data (licence and size), and no reference-implementation
R@10 replication. Real-data numbers require the pinned downloads above.
