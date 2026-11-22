//! `prepare_row` records a row's diversity terms as the whole document's:
//! `diversity_tokens(text)`.  That is byte-exact only while every statistics
//! chunk's terms are already included in those, because the reference
//! (`sag2.py:373-376`) takes the union of the whole text and every chunk.
//! The per-chunk pass that used to materialise that union was redundant and
//! has been deleted, so this test pins the premise of the deletion:
//! `diversity_tokens(chunk.content) ⊆ diversity_tokens(text)`.
//!
//! That inclusion is a property of `chunk_document`, not a probabilistic
//! guess, and it has two halves.  (a) A span boundary never splits an
//! alphanumeric run: spans are `sentence_ranges` / Markdown block ranges, which
//! end on sentence punctuation or `'\n'`, both non-alphanumeric.  (b) A seam
//! between spans never splits one either: adjacent and overlapping spans are
//! merged into one contiguous slice first, and every remaining seam carries
//! either `needs_gap`'s `"\n\n"` or a newline that already ends one side (the
//! concatenation is direct when a part ends with `'\n'` or the next starts with
//! one).  `diversity_tokens` is a per-code-point casefold plus maximal
//! alphanumeric-run split, so neither seam can create a term the whole text
//! does not already have.  This test pins that property over the fixture
//! shapes `tools/differential/corpora.py` generates (anchors plus all twelve
//! `_filler` kinds) and over the adversarial shapes the assignment names:
//! empty/whitespace text, a 3000-character word, `\r\n`, astral code points,
//! combining marks, code blocks, and span boundaries that fall between
//! multi-byte characters.  `build.rs::prepare_row` asserts the same inclusion
//! in debug builds; the debug differential
//! (`tools/differential/run.py`) builds every seed corpus and gate C's search
//! stage builds its corpora, so those check it on real input.
//!
//! Mutation check performed when this test was introduced: changing
//! `source_content_from`'s gap from `"\n\n"` to a letter (`"a"`) makes it
//! fail with the token `"ba"` (`"b"` + gap `"a"`), i.e. the assertion is not
//! vacuous.

use std::collections::BTreeSet;

use sag2_core::{chunk_document, diversity_tokens, DEFAULT_CHUNK_CHARS};
use sag2_index::INSERT_CHUNK_PATH;

/// The build's `chunk_chars` (the reference `DEFAULT_CHUNK_CHARS`).
const TARGET: usize = DEFAULT_CHUNK_CHARS;

/// Assert the property for one text under one raw corpus path.
fn assert_subset(text: &str, path: Option<&str>, label: &str) {
    let whole: BTreeSet<String> = diversity_tokens(text).into_iter().collect();
    let chunks = chunk_document(text, TARGET, path).expect("the default chunk target is valid");
    for (index, chunk) in chunks.iter().enumerate() {
        for token in diversity_tokens(&chunk.content) {
            assert!(
                whole.contains(&token),
                "{label} (path {path:?}) chunk {index}: token {token:?} is missing from the \
                 whole-document terms; the redundant per-chunk pass is not safe for this input"
            );
        }
    }
}

/// Assert both chunkings a row can take.
///
/// The statistics pass always chunks with the raw row path (`chunk_document`
/// resolves `None` to `document.md`).  Only a pathless row chunks a second
/// time, for the insert copy, under
/// [`INSERT_CHUNK_PATH`](sag2_index::INSERT_CHUNK_PATH): a path-bearing row
/// resolves both chunkings to the same path, and `prepare_row` reuses the
/// first result.  Both sets must satisfy the property — the statistics set
/// because its per-chunk loop was the one deleted, the insert set because the
/// insert pass consumes it.
fn check(text: &str, path: Option<&str>, label: &str) {
    assert_subset(text, path, label);
    if path.is_none() {
        assert_subset(text, Some(INSERT_CHUNK_PATH), label);
    }
}

/// The fixed anchor documents from `tools/differential/corpora.py::_anchors`.
fn anchors() -> Vec<(&'static str, String, Option<&'static str>)> {
    let overlap_unit = "句子 overlap. ";
    let overlap_doc = format!(
        "# Overlap heading\n\n{}\n\n## 次级\n\n{}",
        overlap_unit.repeat(120),
        overlap_unit.repeat(120)
    );
    let astral_long: String = "𝐀𝐁𝐂 emoji 😀 内存. "
        .repeat(160)
        .chars()
        .take(3600)
        .collect();
    vec![
        (
            "纯中文标题",
            "内存安全。所有权模型。借用检查器。".to_owned(),
            None,
        ),
        (
            "CJK + Latin 混排",
            "Rust 的所有权模型保证内存安全。Borrow checker 在编译期工作。\n\
             第二段 mixing 中英文 words 与标点！Third sentence ends here."
                .to_owned(),
            None,
        ),
        (
            "Astral",
            "emoji 😀🚀🧬 and math 𝐀𝐁𝐂𝕏 and Deseret 𐐀 plus ✈️ variation selector.".to_owned(),
            None,
        ),
        (
            "Combining",
            "precomposed é vs e\u{301}; standalone \u{301} at the start; a\u{308} n\u{303} \
             o\u{328}; Hangul jamo \u{1100}\u{1161}\u{11a8} and syllable 각."
                .to_owned(),
            None,
        ),
        (
            "Turkish",
            "İstanbul İzmir ß straße ﬁle Ƛ test.".to_owned(),
            None,
        ),
        (
            "Straße",
            "Straße STRASSE strasse ﬁle FILE file ẞ.".to_owned(),
            None,
        ),
        (
            "Unicode 16 additions",
            "after Unicode 15: \u{a7dc} \u{105c0} \u{10d40} \u{1e5d0} in prose.".to_owned(),
            None,
        ),
        (
            "Markdown 文档",
            "---\ntitle: front\n---\n\n# 主标题\n\n段落 one.\n\n## 子标题 ##\n\n\
             - item a\n- item b\n\n```rust\nfn main() {}\n```\n\n### 三级\n\n\
             尾段 with `code`."
                .to_owned(),
            Some("notes.md"),
        ),
        (
            "Nested MD dir",
            "# A\n\nbody A.\n\n## B\n\nbody B.\n\n### C\n\nbody C.".to_owned(),
            Some("docs/deep/path.markdown"),
        ),
        (
            "Upper MD",
            "# Upper heading\n\nbody.".to_owned(),
            Some("UPPER.MD"),
        ),
        (
            "Code file",
            "def f(x):\n    return x + 1\n\nclass A:\n    pass\n".to_owned(),
            Some("mod.py"),
        ),
        (
            "Dockerfile doc",
            "FROM scratch\nRUN echo hi\n".to_owned(),
            Some("Dockerfile"),
        ),
        (
            "Makefile doc",
            "all:\n\techo build\n".to_owned(),
            Some("Makefile"),
        ),
        (
            "JSON doc",
            "{\"a\":1,\"b\":[2,3]}\n".to_owned(),
            Some("data.json"),
        ),
        (
            "Suffix dot",
            "# not a heading\n\nplain text.".to_owned(),
            Some("file."),
        ),
        (
            "Dot path",
            "# not a heading either\n\nplain text.".to_owned(),
            Some("."),
        ),
        (
            "Empty path markdown-shaped",
            "# Heading one\n\nbody text here.\n\n## Sub\n\nmore body.".to_owned(),
            Some(""),
        ),
        (
            "Null path markdown-shaped",
            "# Heading one\n\nbody text here.".to_owned(),
            None,
        ),
        (
            "Trailing slash md",
            "# Heading one\n\nbody text here.\n\n## Sub\n\nmore body.".to_owned(),
            Some("x.md/"),
        ),
        (
            "Trailing slash dot slash md",
            "# Nested heading\n\nnested body.".to_owned(),
            Some("./x.md/"),
        ),
        (
            "Trailing dot segment md",
            "# Collapsed heading\n\ncollapsed body.".to_owned(),
            Some("x.md/."),
        ),
        (
            "Trailing slash dotfile",
            "# not a heading\n\nplain text.".to_owned(),
            Some(".md/"),
        ),
        (
            "Double trailing slash dotfile",
            "# not a heading\n\nplain text.".to_owned(),
            Some(".markdown//"),
        ),
        (
            "Root path",
            "# not a heading\n\nplain text.".to_owned(),
            Some("/"),
        ),
        (
            "Trailing space after slash",
            "# not a heading\n\nplain text.".to_owned(),
            Some("x.md/ "),
        ),
        ("无路径 long line", "x".repeat(3000), None),
        ("Minified", "word ".repeat(900).trim().to_owned(), None),
        (
            "CRLF doc",
            "first line.\r\nsecond line!\r\nthird?".to_owned(),
            None,
        ),
        ("CR only", "alpha.\rbeta.\rgamma.".to_owned(), None),
        (
            "Single char lines",
            "a\nb\nc\nd\ne\nf\ng\nh\n".to_owned(),
            None,
        ),
        (
            "Tabs and spaces",
            "a\tb\tc\n   \n\t\nlast line.".to_owned(),
            None,
        ),
        ("Duplicated", "same body text".to_owned(), None),
        (
            "Padded title",
            "leading and trailing spaces in title.".to_owned(),
            None,
        ),
        ("Overlap doc", overlap_doc, Some("overlap.md")),
        ("Astral long", astral_long, None),
        ("Idx shapes", "filler body for idx rows.".to_owned(), None),
        // Shapes the assignment names explicitly.
        ("Empty document", String::new(), None),
        ("Whitespace document", " \n\t\u{1c}\u{a0}".to_owned(), None),
        ("3000-character word", "x".repeat(3000), None),
        ("5000-character word", "y".repeat(5000), None),
        (
            "Multi-byte sentence boundaries",
            "𝐀𝐁𝐂 内存。".repeat(400),
            None,
        ),
        ("Astral run", "𐐀".repeat(3000), None),
        (
            "Code fence across span boundary",
            format!(
                "```rust\n{}\n```\n\n{}",
                "let x = 1;\n".repeat(400),
                "尾段。".repeat(400)
            ),
            Some("fence.rs"),
        ),
    ]
}

const CJK: &str =
    "内存安全所有权借用生命周期编译器运行时并发线程锁事务索引检索文档句子语义向量排序";

const WORDS: [&str; 20] = [
    "ownership",
    "borrow",
    "lifetime",
    "compiler",
    "runtime",
    "concurrency",
    "thread",
    "lock",
    "transaction",
    "index",
    "retrieval",
    "document",
    "sentence",
    "semantic",
    "vector",
    "ranking",
    "differential",
    "fuzz",
    "corpus",
    "chunk",
];

const ASTRAL: [&str; 9] = ["😀", "🚀", "🧪", "🧬", "𝐀", "𝐁𝐂", "𝕏", "𐐀", "𝔄"];

/// The twelve `CorpusIndex` `_filler` shapes, seeded deterministically.
///
/// The Python generator uses `random.Random(seed)`; reproducing its exact
/// stream is not needed, only the shape family each `position % 12` covers.
/// The anchor documents above pin the fixed content.
struct Filler(u64);

impl Filler {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    /// Inclusive `low..=high`.
    fn range(&mut self, low: usize, high: usize) -> usize {
        low + self.below(high - low + 1)
    }

    fn pick<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.below(values.len())]
    }
}

fn cjk_chars() -> Vec<char> {
    CJK.chars().collect()
}

fn cjk_sentence(rng: &mut Filler, length: Option<usize>) -> String {
    let characters = cjk_chars();
    let length = length.unwrap_or_else(|| rng.range(4, 18));
    let mut sentence: String = (0..length).map(|_| rng.pick(&characters)).collect();
    sentence.push('。');
    sentence
}

fn latin_sentence(rng: &mut Filler) -> String {
    let length = rng.range(3, 9);
    let mut sentence = String::new();
    for index in 0..length {
        if index > 0 {
            sentence.push(' ');
        }
        sentence.push_str(rng.pick(&WORDS));
    }
    sentence.push('.');
    sentence
}

fn mixed_paragraph(rng: &mut Filler) -> String {
    format!(
        "{} {} {}",
        cjk_sentence(rng, None),
        latin_sentence(rng),
        cjk_sentence(rng, None)
    )
}

fn filler(rng: &mut Filler, position: usize) -> (String, String, Option<String>) {
    match position % 12 {
        0 => {
            let title_length = rng.range(2, 6);
            let title = cjk_sentence(rng, Some(title_length));
            let mut text = String::new();
            let sentences = rng.range(1, 8);
            for _ in 0..sentences {
                text.push_str(&cjk_sentence(rng, None));
            }
            (title.trim_end_matches('。').to_owned(), text, None)
        }
        1 => {
            let word = rng.pick(&WORDS);
            let title = format!(
                "{} {}",
                cjk_sentence(rng, Some(4)).trim_end_matches('。'),
                word
            );
            let paragraphs: Vec<String> =
                (0..rng.range(1, 4)).map(|_| mixed_paragraph(rng)).collect();
            (title, paragraphs.join("\n"), None)
        }
        2 => {
            let title = format!("Astral {} {}", rng.pick(&ASTRAL), rng.pick(&WORDS));
            let words: Vec<&str> = (0..rng.range(2, 8)).map(|_| rng.pick(&ASTRAL)).collect();
            let latin = latin_sentence(rng);
            (title, format!("{} {}", words.join(" "), latin), None)
        }
        3 => {
            let bases = [
                "e\u{301}",
                "a\u{308}",
                "o\u{328}",
                "n\u{303}",
                "İ",
                "ı\u{307}",
                "\u{301}x",
                "\u{1100}\u{1161}",
            ];
            let base = rng.pick(&bases);
            let title = format!("Combine {} {}", base, rng.pick(&WORDS));
            (
                title,
                format!("start {base} middle ß ﬁ Ƛ e\u{301}\u{302} end."),
                None,
            )
        }
        4 => {
            let aliases = [
                "München",
                "MÜNCHEN",
                "Munchen",
                "Zürich",
                "ZÜRICH",
                "Ångström",
                "Angstrom",
            ];
            let title = format!("{} {position}", rng.pick(&aliases));
            (title, format!("alias probe {}", latin_sentence(rng)), None)
        }
        5 => {
            let level = rng.range(1, 6);
            let mut text = format!("{} 标题 {position}\n\n", "#".repeat(level));
            let paragraphs: Vec<String> = (0..rng.range(1, 4))
                .map(|_| format!("{} {}", cjk_sentence(rng, None), latin_sentence(rng)))
                .collect();
            text.push_str(&paragraphs.join("\n\n"));
            (format!("MD {position}"), text, Some("doc.md".to_owned()))
        }
        6 => (
            format!("PY {position}"),
            "import os\n\n\ndef g(y):\n    return os.path.join(y, 'x')\n".to_owned(),
            Some("m.py".to_owned()),
        ),
        7 => {
            let text = format!("{} ", mixed_paragraph(rng)).repeat(200);
            let length = rng.range(2200, 4000);
            (
                format!("Long {position}"),
                text.chars().take(length).collect(),
                None,
            )
        }
        8 => {
            let words: Vec<&str> = (0..rng.range(100, 600)).map(|_| rng.pick(&WORDS)).collect();
            (format!("Mini {position}"), words.join(" "), None)
        }
        9 => {
            let lines: Vec<String> = (0..rng.range(1, 5))
                .map(|_| format!("{} {}", cjk_sentence(rng, None), latin_sentence(rng)))
                .collect();
            (format!("CRLF {position}"), lines.join("\r\n"), None)
        }
        10 => {
            let characters = ['a', 'b', 'c', 'd', 'e', 'f', 'g'];
            let lines: Vec<char> = (0..rng.range(1, 10))
                .map(|_| rng.pick(&characters))
                .collect();
            let text = lines
                .iter()
                .map(char::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            (format!("One {position}"), text, None)
        }
        _ => (
            format!("Idx filler {position}"),
            format!("filler body {}", latin_sentence(rng)),
            None,
        ),
    }
}

#[test]
fn every_chunk_term_is_a_whole_document_term() {
    for (label, text, path) in anchors() {
        check(&text, path, label);
    }
    for seed in 1..=5 {
        let mut rng = Filler(seed as u64);
        for position in 0..210 {
            let (title, text, path) = filler(&mut rng, position);
            check(
                &text,
                path.as_deref(),
                &format!("seed {seed} filler {position} {title}"),
            );
        }
    }
}
