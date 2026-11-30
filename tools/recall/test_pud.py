#!/usr/bin/env python3
"""Tests for `tools/recall/pud.py`.

Run with `python3 tools/recall/test_pud.py`.  The generation and verification
tests need no binary.  The end-to-end tests take `sag2-bench` from `$SAG2_BENCH`
(CI's `differential-golden` job sets it), else `target/debug`, else
`target/release` (`tools/recall/README.md`), or skip without one.

Coverage:

* byte-exact corpus/qrels/queries for a three-language fixture with known
  lemmas (including a lemma shared by two forms and a form spread over many
  documents);
* a hand-computed R@1/R@5/R@10/MRR@10 fixture (`alpha`/`zulu`) whose BM25 order
  is forced by term frequency over equal-length documents;
* the committed `fixtures/fused-diagnostic/` fixture, where `RankJudge` + DPP
  move a hit across the R@5 boundary: `baseline` R@5 0.4 vs `fused` R@5 0.2
  while R@10 is 0.8 for both;
* `document_id` is the index's 1-based corpus position, not a 0-based row;
* fail-closed verification: missing files, a nonexistent data directory (the
  same per-entry report as an empty one), the unpinned `data.lock`, a sha256
  mismatch, too few sentences, an unreadable file, invalid UTF-8, and the
  CLI's exit 3;
* fewer than the requested number of eligible query forms fails closed, with
  `--allow-fewer-queries` as the explicit non-protocol opt-in;
* idempotency: two generations are byte-identical and provenance records the
  conllu/corpus/qrels digests and row counts;
* the metric reader takes the `baseline` row, never the `fused` (judge/DPP)
  row;
* the 120-query cap and its determinism;
* a SYNTHETIC three-language end-to-end table.
"""

from __future__ import annotations

import json
import os
import random
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import pud  # noqa: E402

PUD_SCRIPT = Path(__file__).resolve().parent / "pud.py"
FIXTURES = Path(__file__).resolve().parent / "fixtures"
QRELS_HEADER = (
    "# document_id = sag2-index corpus position + 1 (1-based); "
    "rows: qid<TAB>query<TAB>document_id[,document_id...]<TAB>lang\n"
)


# --- fixture construction -------------------------------------------------


def conllu_text(lang: str, sentences: list[list[tuple[str, str, str]]]) -> str:
    """One PUD-shaped block per sentence: sent_id, text, ten-column tokens."""
    lines: list[str] = []
    for index, tokens in enumerate(sentences):
        lines.append(f"# sent_id = {lang}-{index + 1}")
        lines.append("# text = " + " ".join(form for form, _, _ in tokens))
        for position, (form, lemma, upos) in enumerate(tokens, 1):
            lines.append(
                f"{position}\t{form}\t{lemma}\t{upos}\t_\t_\t0\troot\t_\t_"
            )
        lines.append("")
    return "\n".join(lines) + "\n"


def tokenise(sentence: str, lemmas: dict[str, tuple[str, str]]) -> list[tuple[str, str, str]]:
    """Split a fixture sentence and look each form up in `lemmas`."""
    result = []
    for form in sentence.split():
        lemma, upos = lemmas[form.lower()]
        result.append((form, lemma, upos))
    return result


RU_LEMMAS = {
    "москва": ("Москва", "NOUN"),
    "в": ("в", "ADP"),
    "на": ("на", "ADP"),
    "и": ("и", "CCONJ"),
    "стоит": ("стоять", "VERB"),
    "реке": ("река", "NOUN"),
    "идут": ("идти", "VERB"),
    "дожди": ("дождь", "NOUN"),
    "москве": ("москва", "NOUN"),
    "река": ("река", "NOUN"),
    "течёт": ("течь", "VERB"),
    "быстро": ("быстро", "ADV"),
    "шумит": ("шуметь", "VERB"),
    "часто": ("часто", "ADV"),
    "шум": ("шум", "NOUN"),
}
RU_SENTENCES = [
    "Москва стоит на реке",
    "В Москве идут дожди",
    "Река течёт быстро",
    "Москва шумит",
    "Дожди идут часто",
    "Быстро течёт река",
    "Москве идут дожди",
    "Стоит шум",
    "Река шумит часто",
    "Москва и Москве",
    "Идут дожди быстро",
    "На реке стоит шум",
]

DE_LEMMAS = {
    "der": ("der", "DET"),
    "die": ("die", "DET"),
    "am": ("an", "ADP"),
    "und": ("und", "CCONJ"),
    "ist": ("sein", "AUX"),
    "fluss": ("fluss", "NOUN"),
    "fliesst": ("fliessen", "VERB"),
    "schnell": ("schnell", "ADV"),
    "stadt": ("stadt", "NOUN"),
    "liegt": ("liegen", "VERB"),
    "gross": ("gross", "ADJ"),
    "kalt": ("kalt", "ADJ"),
}
DE_SENTENCES = [
    "Der Fluss fliesst schnell",
    "Die Stadt liegt am Fluss",
    "Schnell fliesst der Fluss",
    "Die Stadt ist gross",
    "Der Fluss ist kalt",
    "Kalt fliesst der Fluss",
    "Die Stadt und der Fluss",
    "Gross ist die Stadt",
    "Der Fluss fliesst",
    "Am Fluss liegt die Stadt",
    "Schnell und kalt",
    "Die Stadt am Fluss",
]

EN_LEMMAS = {
    "the": ("the", "DET"),
    "a": ("a", "DET"),
    "is": ("be", "AUX"),
    "harbour": ("harbour", "NOUN"),
    "light": ("light", "NOUN"),
    "guides": ("guide", "VERB"),
    "ships": ("ship", "NOUN"),
    "snow": ("snow", "NOUN"),
    "falls": ("fall", "VERB"),
    "cross": ("cross", "VERB"),
    "cold": ("cold", "ADJ"),
    "winds": ("wind", "NOUN"),
    "ship": ("ship", "NOUN"),
    "quiet": ("quiet", "ADJ"),
    "sails": ("sail", "VERB"),
    "catch": ("catch", "VERB"),
    "shines": ("shine", "VERB"),
}
EN_SENTENCES = [
    "The harbour light guides ships",
    "A light snow falls",
    "Ships cross the harbour",
    "The snow is cold",
    "Cold winds cross the harbour",
    "A ship guides the light",
    "The harbour is quiet",
    "Quiet snow falls",
    "Winds cross the light",
    "The ship sails",
    "Sails catch cold winds",
    "The harbour light shines",
]

# Sorted lower-cased content forms (the fixture stays under the 120-query cap,
# so `sample_words` returns the sorted list unchanged).
RU_QUESTIONS = [
    ("быстро", "3,6,11"),
    ("дожди", "2,5,7,11"),
    ("идут", "2,5,7,11"),
    ("москва", "1,2,4,7,10"),
    ("москве", "1,2,4,7,10"),
    ("река", "1,3,6,9,12"),
    ("реке", "1,3,6,9,12"),
    ("стоит", "1,8,12"),
    ("течёт", "3,6"),
    ("часто", "5,9"),
    ("шумит", "4,9"),
]
DE_QUESTIONS = [
    ("fliesst", "1,3,6,9"),
    ("fluss", "1,2,3,5,6,7,9,10,12"),
    ("gross", "4,8"),
    ("kalt", "5,6,11"),
    ("liegt", "2,10"),
    ("schnell", "1,3,11"),
    ("stadt", "2,4,7,8,10,12"),
]
EN_QUESTIONS = [
    ("catch", "11"),
    ("cold", "4,5,11"),
    ("cross", "3,5,9"),
    ("falls", "2,8"),
    ("guides", "1,6"),
    ("harbour", "1,3,5,7,12"),
    ("light", "1,2,6,9,12"),
    ("quiet", "7,8"),
    ("sails", "10,11"),
    ("shines", "12"),
    ("ship", "1,3,6,10"),
    ("ships", "1,3,6,10"),
    ("snow", "2,4,8"),
    ("winds", "5,9,11"),
]


def corpus_text(lang: str, sentences: list[str]) -> str:
    return "".join(
        '{"title":"%s-%04d","text":"%s"}\n' % (lang, index, text)
        for index, text in enumerate(sentences)
    )


def qrels_text(lang: str, questions: list[tuple[str, str]]) -> str:
    return QRELS_HEADER + "".join(
        f"{lang}:{index:03d}\t{query}\t{ids}\t{lang}\n"
        for index, (query, ids) in enumerate(questions)
    )


def queries_text(lang: str, questions: list[tuple[str, str]]) -> str:
    return "".join(
        f"{lang}:{index:03d}\t{query}\n" for index, (query, _) in enumerate(questions)
    )


def fixture_sources(root: Path) -> list[pud.LanguageSource]:
    """Write the three fixture conllu files and return their sources."""
    languages = [
        ("ru", RU_SENTENCES, RU_LEMMAS),
        ("de", DE_SENTENCES, DE_LEMMAS),
        ("en", EN_SENTENCES, EN_LEMMAS),
    ]
    sources = []
    for lang, sentences, lemmas in languages:
        path = root / f"{lang}.conllu"
        path.write_text(
            conllu_text(lang, [tokenise(sentence, lemmas) for sentence in sentences]),
            encoding="utf-8",
        )
        parsed, sent_ids = pud.parse_conllu(path)
        sources.append(
            pud.LanguageSource(
                lang=lang,
                treebank="synthetic",
                file=path.name,
                url=f"synthetic://{lang}",
                sha256=pud.sha256_file(path),
                conllu_path=path,
                sentences=tuple(parsed),
                sent_id_count=sent_ids,
            )
        )
    return sources


def source_from_sentences(
    root: Path, lang: str, sentences: list[list[tuple[str, str, str]]]
) -> pud.LanguageSource:
    path = root / f"{lang}.conllu"
    path.write_text(conllu_text(lang, sentences), encoding="utf-8")
    parsed, sent_ids = pud.parse_conllu(path)
    return pud.LanguageSource(
        lang=lang,
        treebank="synthetic",
        file=path.name,
        url=f"synthetic://{lang}",
        sha256=pud.sha256_file(path),
        conllu_path=path,
        sentences=tuple(parsed),
        sent_id_count=sent_ids,
    )


def parse_qrels(text: str) -> dict[str, list[int]]:
    rows: dict[str, list[int]] = {}
    for line in text.splitlines():
        if not line or line.startswith("#"):
            continue
        _, query, ids, _ = line.split("\t")
        rows[query] = [int(item) for item in ids.split(",")]
    return rows


def find_bench() -> Path | None:
    try:
        return pud.resolve_bench(None)
    except pud.PudError:
        return None


BENCH = find_bench()


# --- tests ----------------------------------------------------------------


class GenerationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp(prefix="pud-test-"))
        self.addCleanup(shutil.rmtree, self.root)
        self.sources = fixture_sources(self.root)

    def generated(self) -> dict[str, pud.Generated]:
        return {
            source.lang: pud.generate_language(
                source.lang,
                source.sentences,
                docs=12,
                n_queries=120,
                seed=pud.DEFAULT_SEED,
                allow_fewer_queries=True,
            )
            for source in self.sources
        }

    def test_generation_is_byte_exact(self) -> None:
        generated = self.generated()
        expected = {
            "ru": (RU_SENTENCES, RU_QUESTIONS),
            "de": (DE_SENTENCES, DE_QUESTIONS),
            "en": (EN_SENTENCES, EN_QUESTIONS),
        }
        for lang, (sentences, questions) in expected.items():
            with self.subTest(lang=lang):
                self.assertEqual(generated[lang].corpus, corpus_text(lang, sentences))
                self.assertEqual(generated[lang].qrels, qrels_text(lang, questions))
                self.assertEqual(generated[lang].queries, queries_text(lang, questions))
                self.assertEqual(generated[lang].documents, 12)
                self.assertEqual(generated[lang].query_count, len(questions))

    def test_lemma_covers_inflections_and_a_form_covers_documents(self) -> None:
        ru = parse_qrels(self.generated()["ru"].qrels)
        # Москва (doc 1) and Москве (docs 2, 7, 10) share the lemma москва.
        self.assertEqual(ru["москва"], [1, 2, 4, 7, 10])
        self.assertEqual(ru["москве"], ru["москва"])
        # реке occurs in docs 1 and 12, река in docs 3, 6, 9; one lemma covers all.
        self.assertEqual(ru["реке"], [1, 3, 6, 9, 12])
        self.assertEqual(ru["река"], ru["реке"])

        en = parse_qrels(self.generated()["en"].qrels)
        # The form ships (docs 1, 3) and the form ship (docs 6, 10) share a lemma.
        self.assertEqual(en["ship"], [1, 3, 6, 10])
        self.assertEqual(en["ships"], en["ship"])

    def test_document_id_is_one_based(self) -> None:
        # doc 12 is the twelfth row, so id 12 is the highest id.
        ru = parse_qrels(self.generated()["ru"].qrels)
        self.assertEqual(max(max(ids) for ids in ru.values()), 12)
        self.assertNotIn(0, [item for ids in ru.values() for item in ids])

    def test_query_cap_and_determinism(self) -> None:
        sentences = []
        for row in range(12):
            sentences.append(
                [
                    (f"word{row:02d}{column:02d}", f"word{row:02d}{column:02d}", "NOUN")
                    for column in range(12)
                ]
            )
        source = source_from_sentences(self.root, "xx", sentences)
        first = pud.generate_language(
            "xx", source.sentences, docs=12, n_queries=120, seed=7
        )
        second = pud.generate_language(
            "xx", source.sentences, docs=12, n_queries=120, seed=7
        )
        other = pud.generate_language(
            "xx", source.sentences, docs=12, n_queries=120, seed=8
        )
        queries = [line.split("\t")[1] for line in first.queries.splitlines()]
        self.assertEqual(len(queries), 120)
        self.assertEqual(len(set(queries)), 120)
        self.assertEqual(first.queries, second.queries)
        self.assertEqual(first.qrels, second.qrels)
        self.assertNotEqual(first.queries, other.queries)
        qids = [line.split("\t")[0] for line in first.queries.splitlines()]
        self.assertEqual(qids, [f"xx:{index:03d}" for index in range(120)])

    def test_fewer_eligible_forms_than_queries_fails_closed(self) -> None:
        sentences = [
            [(f"form{index}", f"form{index}", "NOUN")] for index in range(8)
        ]
        source = source_from_sentences(self.root, "xx", sentences)
        with self.assertRaises(pud.PudError) as caught:
            pud.generate_language(
                "xx", source.sentences, docs=8, n_queries=120, seed=7
            )
        message = str(caught.exception)
        self.assertIn("only 8 eligible query forms", message)
        self.assertIn("120 queries requested", message)
        self.assertIn("--allow-fewer-queries", message)
        allowed = pud.generate_language(
            "xx",
            source.sentences,
            docs=8,
            n_queries=120,
            seed=7,
            allow_fewer_queries=True,
        )
        self.assertEqual(allowed.eligible_forms, 8)
        self.assertEqual(allowed.query_count, 8)


class ConlluTest(unittest.TestCase):
    def test_multiword_and_empty_nodes_are_skipped(self) -> None:
        root = Path(tempfile.mkdtemp(prefix="pud-conllu-"))
        self.addCleanup(shutil.rmtree, root)
        path = root / "xx.conllu"
        path.write_text(
            "# sent_id = xx-1\n# text = va t'il\n"
            "1-2\tva-t\t_\t_\t_\t_\t_\t_\t_\t_\n"
            "1\tva\taller\tVERB\t_\t_\t0\troot\t_\t_\n"
            "2\tt'il\t_\t_\t_\t_\t_\t_\t_\t_\n"
            "2.1\t_\t_\t_\t_\t_\t_\t_\t_\t_\n\n",
            encoding="utf-8",
        )
        sentences, count = pud.parse_conllu(path)
        self.assertEqual(count, 1)
        self.assertEqual([token.form for token in sentences[0].tokens], ["va", "t'il"])
        self.assertEqual(sentences[0].text, "va t'il")

    def test_missing_text_is_an_error(self) -> None:
        root = Path(tempfile.mkdtemp(prefix="pud-conllu-"))
        self.addCleanup(shutil.rmtree, root)
        path = root / "xx.conllu"
        path.write_text(
            "# sent_id = xx-1\n1\talpha\talpha\tNOUN\t_\t_\t0\troot\t_\t_\n\n",
            encoding="utf-8",
        )
        with self.assertRaises(pud.PudError) as caught:
            pud.parse_conllu(path)
        self.assertIn("no `# text = ` line", str(caught.exception))


def _long_conllu(count: int) -> str:
    return conllu_text(
        "xx",
        [[("alpha", "alpha", "NOUN")] for _ in range(count)],
    )


class VerificationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp(prefix="pud-verify-"))
        self.addCleanup(shutil.rmtree, self.root)
        self.data = self.root / "data"
        self.data.mkdir()

    def entry(self, **overrides) -> dict:
        entry = {
            "lang": "xx",
            "treebank": "UD_Test-PUD",
            "file": "xx_pud-ud-test.conllu",
            "url": "https://example.invalid/UD_Test-PUD/r2.12/xx_pud-ud-test.conllu",
            "sha256": None,
            "pin": "missing",
        }
        entry.update(overrides)
        return entry

    def test_missing_files_name_file_treebank_and_url(self) -> None:
        entries = pud.load_lock()
        with self.assertRaises(pud.DataError) as caught:
            pud.verify_data(self.data, entries, docs=400)
        message = str(caught.exception)
        self.assertEqual(len(caught.exception.problems), len(entries))
        self.assertIn("UD_English-PUD", message)
        self.assertIn("en_pud-ud-test.conllu", message)
        self.assertIn("https://raw.githubusercontent.com/UniversalDependencies/UD_English-PUD", message)
        self.assertIn("is missing", message)

    def test_nonexistent_directory_reports_every_entry(self) -> None:
        entries = pud.load_lock()
        absent = self.root / "absent"
        empty = self.root / "empty"
        empty.mkdir()

        def problems_for(directory: Path) -> list[str]:
            with self.assertRaises(pud.DataError) as caught:
                pud.verify_data(directory, entries, docs=400)
            return caught.exception.problems

        absent_problems = problems_for(absent)
        empty_problems = problems_for(empty)
        self.assertEqual(len(absent_problems), len(entries))
        self.assertEqual(
            [problem.replace(str(absent), "<data>") for problem in absent_problems],
            [problem.replace(str(empty), "<data>") for problem in empty_problems],
        )
        message = "\n".join(absent_problems)
        for entry in entries:
            self.assertIn(entry["treebank"], message)
            self.assertIn(entry["file"], message)
            self.assertIn(entry["url"], message)

    def test_unpinned_lock_fails_closed(self) -> None:
        (self.data / "xx_pud-ud-test.conllu").write_text(
            _long_conllu(400), encoding="utf-8"
        )
        with self.assertRaises(pud.DataError) as caught:
            pud.verify_data(self.data, [self.entry()], docs=400)
        message = str(caught.exception)
        self.assertIn("pins no sha256", message)
        self.assertIn(pud.sha256_file(self.data / "xx_pud-ud-test.conllu"), message)
        self.assertIn('"pin": "pinned"', message)

    def test_sha256_mismatch_names_both_digests(self) -> None:
        path = self.data / "xx_pud-ud-test.conllu"
        path.write_text(_long_conllu(400), encoding="utf-8")
        expected = "0" * 64
        with self.assertRaises(pud.DataError) as caught:
            pud.verify_data(
                self.data,
                [self.entry(sha256=expected, pin="pinned")],
                docs=400,
            )
        message = str(caught.exception)
        self.assertIn("sha256 mismatch", message)
        self.assertIn(expected, message)
        self.assertIn(pud.sha256_file(path), message)

    def test_too_few_sentences(self) -> None:
        path = self.data / "xx_pud-ud-test.conllu"
        path.write_text(_long_conllu(399), encoding="utf-8")
        with self.assertRaises(pud.DataError) as caught:
            pud.verify_data(
                self.data,
                [self.entry(sha256=pud.sha256_file(path), pin="pinned")],
                docs=400,
            )
        message = str(caught.exception)
        self.assertIn('399 "# sent_id" lines', message)
        self.assertIn("need at least 400", message)

    @unittest.skipIf(
        not hasattr(os, "geteuid") or os.geteuid() == 0,
        "root ignores file mode bits",
    )
    def test_unreadable_file_is_a_data_error(self) -> None:
        path = self.data / "xx_pud-ud-test.conllu"
        path.write_text(_long_conllu(400), encoding="utf-8")
        digest = pud.sha256_file(path)
        path.chmod(0)
        self.addCleanup(path.chmod, 0o644)
        with self.assertRaises(pud.DataError) as caught:
            pud.verify_data(
                self.data, [self.entry(sha256=digest, pin="pinned")], docs=400
            )
        message = str(caught.exception)
        self.assertIn("xx_pud-ud-test.conllu", message)
        self.assertIn("cannot be read", message)

    def test_invalid_utf8_file_is_a_data_error(self) -> None:
        path = self.data / "xx_pud-ud-test.conllu"
        path.write_bytes(b"\xff\xfe\x00\x00")
        with self.assertRaises(pud.DataError) as caught:
            pud.verify_data(
                self.data,
                [self.entry(sha256=pud.sha256_file(path), pin="pinned")],
                docs=400,
            )
        message = str(caught.exception)
        self.assertIn("xx_pud-ud-test.conllu", message)
        self.assertIn("not valid UTF-8", message)

    def test_pinned_400_sentence_file_verifies_and_samples_120(self) -> None:
        sentences = [
            [
                (f"word{row:03d}{column}", f"word{row:03d}{column}", "NOUN")
                for column in range(3)
            ]
            for row in range(400)
        ]
        path = self.data / "xx_pud-ud-test.conllu"
        path.write_text(conllu_text("xx", sentences), encoding="utf-8")
        entries = [self.entry(sha256=pud.sha256_file(path), pin="pinned")]
        sources = pud.verify_data(self.data, entries, docs=400)
        self.assertEqual(len(sources), 1)
        self.assertEqual(sources[0].sent_id_count, 400)
        generated = pud.generate_language(
            "xx",
            sources[0].sentences,
            docs=400,
            n_queries=120,
            seed=pud.DEFAULT_SEED,
        )
        self.assertEqual(generated.documents, 400)
        self.assertEqual(generated.eligible_forms, 1200)
        self.assertEqual(generated.query_count, 120)

    def test_malformed_lock_is_rejected(self) -> None:
        path = self.root / "lock.json"
        path.write_text(
            json.dumps(
                {
                    "schema": 1,
                    "entries": [self.entry(sha256=None, pin="pinned")],
                }
            ),
            encoding="utf-8",
        )
        with self.assertRaises(pud.DataError) as caught:
            pud.load_lock(path)
        self.assertIn("sha256 must be 64 lowercase hex digits", str(caught.exception))

    def test_cli_exits_3_for_empty_data(self) -> None:
        out = self.root / "out"
        completed = subprocess.run(
            [
                sys.executable,
                str(PUD_SCRIPT),
                "--data",
                str(self.data),
                "--out",
                str(out),
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(completed.returncode, 3, completed.stderr)
        self.assertIn("data verification failed (13 problem(s))", completed.stderr)
        self.assertIn("en_pud-ud-test.conllu", completed.stderr)
        self.assertIn("UD_Vietnamese-VTB", completed.stderr)
        self.assertIn("upstream:", completed.stderr)
        self.assertFalse(out.exists())

    def test_cli_exits_3_for_nonexistent_data(self) -> None:
        out = self.root / "out-absent"
        completed = subprocess.run(
            [
                sys.executable,
                str(PUD_SCRIPT),
                "--data",
                str(self.root / "absent"),
                "--out",
                str(out),
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(completed.returncode, 3, completed.stderr)
        self.assertIn("data verification failed (13 problem(s))", completed.stderr)
        self.assertIn("is missing", completed.stderr)
        self.assertIn("en_pud-ud-test.conllu", completed.stderr)
        self.assertIn("UD_Greek-GDT", completed.stderr)
        self.assertIn("upstream:", completed.stderr)
        self.assertFalse(out.exists())


class IdempotencyTest(unittest.TestCase):
    def test_two_generations_are_byte_identical(self) -> None:
        root = Path(tempfile.mkdtemp(prefix="pud-idem-"))
        self.addCleanup(shutil.rmtree, root)
        (root / "src").mkdir()
        sources = fixture_sources(root / "src")
        first = root / "first"
        second = root / "second"
        _, provenance = pud.evaluate(
            sources,
            first,
            docs=12,
            n_queries=120,
            seed=5,
            bench=None,
            synthetic=True,
            allow_fewer_queries=True,
        )
        pud.evaluate(
            sources,
            second,
            docs=12,
            n_queries=120,
            seed=5,
            bench=None,
            synthetic=True,
            allow_fewer_queries=True,
        )
        for relative in [
            "ru/corpus",
            "de/corpus",
            "en/corpus",
            "ru/qrels",
            "de/qrels",
            "en/qrels",
            "ru/queries",
            "de/queries",
            "en/queries",
        ]:
            language, kind = relative.split("/")
            suffix = ".jsonl" if kind == "corpus" else ".tsv"
            with self.subTest(artifact=relative):
                self.assertEqual(
                    (first / kind / f"{language}{suffix}").read_bytes(),
                    (second / kind / f"{language}{suffix}").read_bytes(),
                )
        self.assertEqual(
            (first / "provenance.json").read_bytes(),
            (second / "provenance.json").read_bytes(),
        )
        self.assertTrue(provenance["synthetic"])
        for language in provenance["languages"]:
            self.assertEqual(len(language["corpus"]["sha256"]), 64)
            self.assertEqual(language["corpus"]["rows"], 12)
            self.assertEqual(language["qrels"]["rows"], language["queries"])
            self.assertEqual(language["conllu"]["sentences_used"], 12)


class MetricSourceTest(unittest.TestCase):
    def test_reader_takes_baseline_not_fused(self) -> None:
        text = (
            "# sag2-bench recall\n"
            "scope\tranked\tn\tR@1\tR@5\tR@10\tMRR@10\n"
            "ru\tfused\t120\t0.900000\t0.900000\t0.900000\t0.900000\n"
            "ru\tbaseline\t120\t0.100000\t0.200000\t0.300000\t0.400000\n"
            "total\tfused\t120\t0.900000\t0.900000\t0.900000\t0.900000\n"
            "total\tbaseline\t120\t0.100000\t0.200000\t0.300000\t0.400000\n"
        )
        table = pud.parse_recall_tsv(text)
        metrics = pud.retrieval_metrics(table, "ru")
        self.assertEqual(metrics["R@10"], 0.3)
        self.assertEqual(metrics["MRR@10"], 0.4)

        results = [
            {
                "lang": "ru",
                "treebank": "test",
                "queries": 120,
                "R@1": 0.1,
                "R@5": 0.2,
                "R@10": metrics["R@10"],
                "MRR@10": metrics["MRR@10"],
                "fused_R@5": table[("ru", "fused")]["R@5"],
                "pool": 100.0,
                "p50_ms": 1.0,
                "p95_ms": 2.0,
                "qps": 10.0,
            }
        ]
        provenance = {
            "protocol": {
                "documents_per_language": 400,
                "queries_per_language": 120,
                "seed": 1,
                "metric_source": "baseline",
                "candidate_k": 100,
            }
        }
        markdown = pud.render_markdown(
            results, provenance, synthetic=True, bench=Path("sag2-bench")
        )
        row = next(line for line in markdown.splitlines() if line.startswith("| ru |"))
        cells = [cell.strip() for cell in row.strip("|").split("|")]
        self.assertEqual(cells[5], "30.0%")  # R@10 column
        self.assertEqual(cells[10], "90.0%")  # diagnostic fused column
        self.assertIn("SYNTHETIC FIXTURE", markdown)


class FusedDiagnosticTest(unittest.TestCase):
    """The committed fixture where judge/DPP reorders across the R@5 boundary."""

    FIXTURE = FIXTURES / "fused-diagnostic"

    @unittest.skipIf(BENCH is None, "sag2-bench is not built; run cargo build -p sag2-bench")
    def test_fused_diagnostic_diverges_at_r5(self) -> None:
        root = Path(tempfile.mkdtemp(prefix="pud-fused-"))
        self.addCleanup(shutil.rmtree, root)
        build_dir = root / "build"
        pud.run_tool(
            [
                str(BENCH),
                "build",
                "--input",
                str(self.FIXTURE / "corpus.jsonl"),
                "--output",
                str(build_dir),
                "--repeat",
                "1",
                "--keep",
                "--index-workers",
                "1",
            ],
            "build [fused-diagnostic]",
        )
        table = pud.parse_recall_tsv(
            pud.run_tool(
                [
                    str(BENCH),
                    "recall",
                    "--index",
                    str(build_dir / "index" / "index.sqlite"),
                    "--qrels",
                    str(self.FIXTURE / "qrels.tsv"),
                    "--k",
                    "1,5,10",
                    "--max-hops",
                    "0",
                    "--format",
                    "tsv",
                ],
                "recall [fused-diagnostic]",
            )
        )
        baseline = pud.retrieval_metrics(table, "xx")
        fused = table[("xx", "fused")]
        # `rank_dpp` permutes only the top 10, so the top-10 set — and R@10 — is
        # identical; a diagnostic at R@10 could never show the judge's effect.
        self.assertAlmostEqual(baseline["R@10"], 0.8, places=6)
        self.assertAlmostEqual(fused["R@10"], 0.8, places=6)
        # Across the R@5 boundary DPP moves relevant id 3 out of the top five.
        self.assertAlmostEqual(baseline["R@5"], 0.4, places=6)
        self.assertAlmostEqual(fused["R@5"], 0.2, places=6)
        self.assertNotEqual(baseline["R@5"], fused["R@5"])


class EndToEndTest(unittest.TestCase):
    """`alpha`/`zulu`: equal-length documents make BM25 order hand-computable."""

    def hand_fixture(self, root: Path) -> pud.LanguageSource:
        sentences = [
            "alpha alpha alpha alpha alpha zulu zulu zulu zulu zulu",
            "alpha alpha alpha alpha zulu zulu zulu zulu zulu zulu",
            "alpha alpha alpha zulu zulu zulu zulu zulu zulu zulu",
        ] + ["zulu zulu zulu zulu zulu zulu zulu zulu zulu zulu"] * 9
        tokens = [
            [(form, form, "NOUN") for form in sentence.split()] for sentence in sentences
        ]
        return source_from_sentences(root, "xx", tokens)

    @unittest.skipIf(BENCH is None, "sag2-bench is not built; run cargo build -p sag2-bench")
    def test_hand_computed_recall(self) -> None:
        root = Path(tempfile.mkdtemp(prefix="pud-hand-"))
        self.addCleanup(shutil.rmtree, root)
        (root / "src").mkdir()
        source = self.hand_fixture(root / "src")
        results, provenance = pud.evaluate(
            [source],
            root / "out",
            docs=12,
            n_queries=120,
            seed=pud.DEFAULT_SEED,
            bench=BENCH,
            synthetic=True,
            allow_fewer_queries=True,
        )
        row = results[0]
        # alpha: relevant 3,3,3,6,6,6,9,9,9,12,12  -> ids 1,2,3 (tf 5 > 4 > 3)
        # zulu:  relevant all 12 docs; tf 10 for ids 4..12, then 3, 2, 1
        self.assertAlmostEqual(row["R@1"], (1 / 3 + 1 / 12) / 2, places=6)
        self.assertAlmostEqual(row["R@5"], (1.0 + 5 / 12) / 2, places=6)
        self.assertAlmostEqual(row["R@10"], (1.0 + 10 / 12) / 2, places=6)
        self.assertAlmostEqual(row["MRR@10"], 1.0, places=6)
        self.assertEqual(row["queries"], 2)
        self.assertIsNotNone(row["fused_R@5"])
        self.assertEqual(provenance["languages"][0]["corpus"]["rows"], 12)
        self.assertGreater(row["pool"], 0.0)

    @unittest.skipIf(BENCH is None, "sag2-bench is not built; run cargo build -p sag2-bench")
    def test_synthetic_protocol_scale(self) -> None:
        """400 documents and the 120-query cap, the size the real protocol uses."""
        root = Path(tempfile.mkdtemp(prefix="pud-scale-"))
        self.addCleanup(shutil.rmtree, root)
        (root / "src").mkdir()
        vocabulary = [f"word{index:03d}" for index in range(150)]
        engine = random.Random(11)
        sentences = [
            [(word, word, "NOUN") for word in (engine.choice(vocabulary) for _ in range(8))]
            for _ in range(400)
        ]
        source = source_from_sentences(root / "src", "xx", sentences)
        results, provenance = pud.evaluate(
            [source],
            root / "out",
            docs=400,
            n_queries=120,
            seed=pud.DEFAULT_SEED,
            bench=BENCH,
            synthetic=True,
        )
        row = results[0]
        self.assertEqual(row["queries"], 120)
        self.assertEqual(provenance["languages"][0]["corpus"]["rows"], 400)
        self.assertGreater(row["R@10"], 0.0)
        self.assertLessEqual(row["R@10"], 1.0)
        self.assertGreater(row["pool"], 10.0)

    @unittest.skipIf(BENCH is None, "sag2-bench is not built; run cargo build -p sag2-bench")
    def test_synthetic_three_language_table(self) -> None:
        root = Path(tempfile.mkdtemp(prefix="pud-e2e-"))
        self.addCleanup(shutil.rmtree, root)
        (root / "src").mkdir()
        sources = fixture_sources(root / "src")
        results, provenance = pud.evaluate(
            sources,
            root / "out",
            docs=12,
            n_queries=120,
            seed=pud.DEFAULT_SEED,
            bench=BENCH,
            synthetic=True,
            allow_fewer_queries=True,
        )
        self.assertEqual(len(results), 3)
        for row in results:
            with self.subTest(lang=row["lang"]):
                self.assertGreater(row["queries"], 0)
                self.assertIsNotNone(row["R@10"])
                self.assertGreaterEqual(row["R@10"], 0.0)
                self.assertLessEqual(row["R@10"], 1.0)
        markdown = pud.render_markdown(
            results, provenance, synthetic=True, bench=BENCH
        )
        self.assertIn("SYNTHETIC FIXTURE", markdown)
        self.assertIn("| macro |", markdown)
        print(markdown)


if __name__ == "__main__":
    unittest.main(verbosity=2)
