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
(`fused R@10`) is a diagnostic: on a 20-document fixture where fused and
baseline both recall the same documents, DPP still moved a relevant document
across the R@5 boundary (`baseline` 0.2, `fused` 0.4), which is why the fused
row must not be reported as recall.

## Data

`data.lock` lists the 13 treebanks: the 11 PUD languages (`en de fr pl zh ja ko
ru ar th hi`), plus `UD_Vietnamese-VTB` and `UD_Greek-GDT`. Every entry is
currently `pin: "missing"` with `sha256: null`; the official files are not on
this machine and no digest was invented. **The tool fails closed on it**: a
missing file, an unpinned digest, a digest mismatch, or fewer than 400
`# sent_id` lines gives exit 3 and names the treebank, expected file name,
digest state and upstream URL.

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
(120), `--langs en,de,...` (default: every lock entry).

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

No binary is needed for generation/verification/idempotency tests. The two
end-to-end tests are skipped unless `sag2-bench` is built. The tests cover:

* byte-exact corpus/qrels/queries for a three-language, twelve-sentence
  fixture (including `Москва`/`Москве` sharing a lemma and `ship`/`ships`
  spanning documents);
* a hand-computed R@1/R@5/R@10/MRR@10 fixture: equal-length documents with
  `alpha` at tf 5/4/3 and `zulu` at tf 10/7/6/5, giving R@10 = (1 + 10/12) / 2;
* fail-closed verification: missing files, unpinned digests, a digest
  mismatch, 399 sentences, and the CLI's exit 3;
* idempotency: two generations are byte-identical and provenance records the
  digests and row counts;
* the metric reader takes `baseline` and never `fused`;
* the 120-query cap, its uniqueness and its determinism;
* a SYNTHETIC three-language end-to-end table.

Synthetic fixtures validate the harness only. Their numbers must never be
reported as multilingual recall; the report labels them `SYNTHETIC`.

## Non-goals

No R intervention, profile/dictionary changes or `ml-N` version numbers. No
redistribution of UD data (licence and size), and no reference-implementation
R@10 replication. Real-data numbers require the pinned downloads above.
