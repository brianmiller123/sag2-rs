# Third-party data: jieba `dict.txt`

`dict.txt` is a byte-for-byte copy of the dictionary that ships with
**jieba 0.42.1** (the reference implementation's tokenizer, `sag2.py:49`):

| field | value |
| --- | --- |
| source | `site-packages/jieba/dict.txt` from `jieba==0.42.1` |
| sha256 | `7197c3211ddd98962b036cdf40324d1ea2bfaa12bd028e68faa70111a88e12a8` |
| bytes | 5,071,852 |
| lines | 349,046 |

It is vendored because design §4.3 forbids using jieba-rs's own bundled
dictionary (its version is unknown and would drift both the DAG and `FREQ`).
The port reads it in two places, both at build time:

* `build.rs` extracts the codepoint-length <= 3 entries into a sorted,
  NUL-separated `FREQ` blob with one `u32` anchor every 64 entries (rule 5 of
  design §4.1) plus the pure-ASCII and ASCII/CJK-crossing dictionary words.
* `tokenize` hands the same bytes to `jieba_rs::Jieba::with_dict`, which builds
  the prefix tree used for the DAG.

The file is unmodified; any local edit invalidates the Gate D evidence and the
`manifest.json` provenance recorded by `tools/export_golden.py`.

License: jieba is MIT-licensed (see the upstream repository).

# Third-party data: `allkeys-9.0.0.txt`

`allkeys-9.0.0.txt` is the DUCET 9.0.0 table that ships with **pyuca 1.2**, the
collation implementation the reference imports (`sag2.py:50`, design §5.1):

| field | value |
| --- | --- |
| source | `site-packages/pyuca/allkeys-9.0.0.txt` from `pyuca==1.2` |
| sha256 | `0633f4520c99f249b0c53aa1442cd2521702041fb00a32df944fec13c9da3ed5` |
| bytes | 1,808,188 |
| entries | 30,677 (29,809 single code points, 864 two, 4 three) |
| collation elements | 36,624 (largest entry 18; maximum weight 65533) |
| `@implicitweights` | `17000..18AFF; FB00` (Tangut and Tangut Components) |

It is vendored because no crate implements UCA 9.0.0 (design §5.1), and the
gate requires byte-exact parity with pyuca 1.2 rather than a newer UCA. The
port reads it at build time only: `build.rs` compiles it into the sorted
longest-prefix table `sag2-core` embeds (design §5.4 item 2).

Two properties of this file matter to the port:

* every collation element carries exactly three weights (no `[.x.x.x.x]`
  fourth weight), so pyuca's fourth level is always empty;
* `[*` marks 7,123 entries as variable, and pyuca assigns them the same
  three weights as `[.` entries — the port must do the same (design §5.4
  item 5).

The file is unmodified; any local edit changes the sort keys Gate B certifies.
The digest is also recorded as `uca_keys_sha256` in the index provenance
(`crates/sag2-index/src/open.rs`).

License: the DUCET file is distributed under the Unicode Terms of Use
(https://www.unicode.org/copyright.html).

# Third-party data: Thai `thai/words_th.txt`

`thai/words_th.txt` is the `words_th` corpus word list that ships with
**PyThaiNLP**, the dictionary the reference `newmm` tokenizer reads:

| field | value |
| --- | --- |
| source | `https://raw.githubusercontent.com/PyThaiNLP/pythainlp/dev/pythainlp/corpus/words_th.txt` |
| upstream commit | `PyThaiNLP/pythainlp` `dev` @ `269d0f9e940b71e1f4cfb8913cdef622d3bd378c` (2026-11-13) |
| pinned URL | `https://raw.githubusercontent.com/PyThaiNLP/pythainlp/269d0f9e940b71e1f4cfb8913cdef622d3bd378c/pythainlp/corpus/words_th.txt` |
| sha256 | `12bf4d04e8d59a8b235eb9e7ac59b18e5f4d56320f25e75e9c9f8f565543b481` |
| bytes | 1,520,294 |
| lines | 62,109 |
| license | CC0-1.0 (public domain dedication) |

The commit is the `dev` tip the file was captured from; that tree and its
descendants carry the digest above, while the release branch's copy differs
(`35f65d43…`, 62,107 lines), which is why the URL is pinned to a commit and not
to a branch name.  `crates/sag2-core/src/analysis/segment/thai.rs` asserts the
digest, the byte count and the line count, so an edit to the vendored file is a
test failure rather than a silent re-segmentation.

It is vendored because `nlpo3` 1.4.0 (Apache-2.0) implements Thai `newmm`
segmentation but ships no dictionary. One word per line; 611 of the lines are
multi-word expressions that keep their inner spaces (`newmm` matches them as one
unit). The port reads the file at build time only: `include_str!` in
`crates/sag2-core/src/analysis/segment/thai.rs` builds the tokenizer trie once
per process, so `multilingual-v1-th` builds and runs offline and every build
segments with the same list.

The file is unmodified; any local edit changes every `multilingual-v1-th` token
stream and invalidates the pinned segmentations in
`crates/sag2-core/tests/thai_segmentation.rs`.

# Generated data: `unicode/*.bin`

`unicode/` holds the 13 compact tables `crates/sag2-core/src/unicode.rs`
`include_bytes!`s. They are derived data, not a third-party download: the only
input is the exporter's exhaustive per-code-point dump (`golden/unicode_*.bin.gz`,
`tools/export_golden.py` over CPython 3.12.11's `unicodedata`), which the
published package cannot reach.

| field | value |
| --- | --- |
| generator | `cargo run -p sag2-unicode-tool` (`crates/sag2-unicode-tool`, `publish = false`) |
| input | `golden/unicode_{lower,casefold,combining,categories,alnum,nfd,nfkd,compose}.bin.gz` |
| unicode version | 15.0.0 (`unicodedata.unidata_version` of the reference interpreter) |
| total bytes | 1,535,417 |

The crate ships the generated files so `cargo build` reads nothing outside its
own directory: crates.io packages only the crate's files, and the old build
script's `../../golden` read fails inside a `.crate`. The digests below are
what the generator emitted; rerunning it must reproduce them byte for byte,
and `crates/sag2-core/tests/unicode_tables.rs` recomputes every digest so an
edit is a test failure rather than a silent re-tokenisation.

| file | bytes | sha256 |
| --- | --- | --- |
| `lower.bin` | 24,365 | `f71da8d2bc3ea70352cd84026ddda2f8f8a2bc7ae6aeaa8a74450aaf076f041e` |
| `casefold.bin` | 26,014 | `abe2ee770b2f65ed4b7253042fe8f0262e80d64a2f97f17e4e2d5826c7520b02` |
| `combining.bin` | 4,614 | `c09589f55002b71a7f55ac0b0b21c67250d65d00bd101e9cc690d71847720533` |
| `letters.bin` | 139,264 | `b7942aedb1cb2a3a0204ed1df8a9eb06a04a3263f1528af52d4190e9d42b8935` |
| `numbers.bin` | 139,264 | `5859e116da73fc314b4cd8086eef93540e32ee73212998d8ea3b8f9d39415c4f` |
| `uppercase.bin` | 139,264 | `fcebc3d5ac8e382eb46ae5c232e836cd87c41e454c1f71d626e48b42f174371b` |
| `marks.bin` | 139,264 | `a5fb8321c31b284023318bdb49e097ef94d1c626b6db42c75be50a12be25a4fe` |
| `alnum.bin` | 139,264 | `acab70133e387f38649d26352dc07cb83e80b2e57527baa7170fcbb4c264bcdc` |
| `cased.bin` | 139,264 | `200d72f800f38cc0603f8f8a53756f4e3a2dabe0e6bfde3550bdfa8d4c6ec26f` |
| `case_ignorable.bin` | 139,264 | `c0b4d8cc568e1d6eb9f7b330fee03706800ce8ca3b6ca782d35c9b52e86c2c8b` |
| `nfd.bin` | 43,286 | `8cdb77c4e2b89c3fc801e04aa0820019b280b389173ac8ae09d31ee715ed393a` |
| `nfkd.bin` | 450,994 | `f4b9b4c5833da4ee6c558c0c60f8f114723beaf821c57feb904f7cc17b1f5997` |
| `compose.bin` | 11,296 | `681bd579fe4669312a24edd195961a20b5a49552f57decce3472bd6d610eb8ab` |

The exporter's NFKC sparse table is **not** vendored: the runtime derives NFKC
from `nfkd.bin` + `compose.bin` (see `unicode.rs`), so a table nothing
`include_bytes!`s would be dead weight in the package.

License: the tables are Unicode character data (Unicode 15.0.0) as exposed by
CPython's `unicodedata`, so they carry the Unicode Terms of Use
(https://www.unicode.org/copyright.html) and the PSF licence for the parts that
come from CPython.

# Test fixture: `tests/data/multilingual.jsonl` (sag2-index)

`crates/sag2-index/tests/data/multilingual.jsonl` is the multilingual recall
fixture the T7 regression test reads
(`crates/sag2-index/tests/multilingual.rs`). It is **self-authored**: every
document, query and content word in it was written for this repository. No text
is copied from UD, MIRACL, Tatoeba or any other corpus, so there is no
third-party licence or attribution attached to it.

| field | value |
| --- | --- |
| packs | 30 (one JSON line each, one language per pack) |
| languages | `ru ar hi el vi th pl ja ko de fr zh it es ro nl sv da nb pt cs sr et hu fi tr mt bg uk en` |
| per pack | 10 documents (2-4 sentences), 10-11 labelled queries, 12 content words |
| states | `measured` 25 (hi th pl ko de fr zh it es ro nl sv da nb pt cs sr et hu fi tr mt bg uk en: pinned word-rate target and `Sag2ZhV1` baseline), `deferred` 4 (ru ar el vi: plan §5 batch 2 owns the Snowball/Arabic/Vietnamese stemmer, so only the rate is printed), `dictionary required` 1 (ja: asserted to return `AnalysisError::DictionaryMissing`, never a character stream) |
| decoys | `chars` or `words` per pack (which stream the derived decoys reorder) |
| fold pairs | 8 declared spellings that must collapse onto one term (e.g. `ѝ`/`и`, `İstanbul`/`istanbul`, the Ukrainian apostrophes) |
| used for | word-rate targets, the pinned `Sag2ZhV1` baseline, and the Lexical-vs-Phrase3 R@10 comparison |

The R@10 evaluation adds decoy documents derived deterministically from the
fixture itself (its own token stream, rotated: words for the word-level
profiles, characters for the character-level ones). The decoys are unlabelled
negatives generated inside the test - they are not part of this file and are
not a corpus.
