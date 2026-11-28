//! `ipadic-mini`: the tiny Japanese dictionary the lindera tests build at run
//! time.
//!
//! `tests/data/ipadic-mini/` is the *source* of a dictionary small enough to
//! commit: a 19-word lexicon (`lex.csv`), a three-category character definition
//! (`char.def`), one unknown-word entry per category (`unk.def`) and a 1x1
//! connection matrix (`matrix.def`) — the four files lindera's builder reads.
//! Nothing compiled is committed: every test calls [`committed`] or [`build`],
//! which runs lindera's own `DictionaryBuilder` into a temporary directory, so
//! the tests exercise the loader, the lattice and the fingerprint on the same
//! kind of directory a real ipadic is, without its ≈ 10.5 MB.
//!
//! The lexicon covers the three Japanese test inputs —
//! `東京都に住んでいます。`, `東京都に住んでいます。図書館で本を読みます。` and
//! `図書館には本がたくさんあります。` — as
//! `東京都 / に / 住ん / で / い / ます / 。` and so on; `。` is no lexicon word,
//! so every input also goes through the unknown-word table.  The shorter
//! spellings `東京`, `京都`, `都`, `図書` and `館` are words too, each costing
//! more than the whole they are part of, so the lattice has to pick the
//! longest word: a segmentation that settles for the parts shows in every
//! exact-token assertion.  Unknown single characters cost more than any word.
//!
//! Both test crates include this file by path: `sag2-core`'s
//! `tests/lindera_dictionary.rs` and `sag2-index`'s `tests/expansion_words.rs`.
//! It is the one copy of the builder call.  `lindera-dictionary` is a
//! dev-dependency of those two crates and of nothing else.
//!
//! Editing the sources: keep `lex.csv` sorted by surface (code-point order),
//! give every row the default schema's 13 fields, and keep a word's cost below
//! the sum of the costs of the words it replaces.

use std::fs;
use std::path::Path;

use lindera_dictionary::builder::DictionaryBuilder;
use lindera_dictionary::dictionary::metadata::Metadata;

/// The committed sources, by the file names lindera's builder reads.
const SOURCES: [(&str, &str); 4] = [
    ("lex.csv", include_str!("../data/ipadic-mini/lex.csv")),
    ("char.def", include_str!("../data/ipadic-mini/char.def")),
    ("unk.def", include_str!("../data/ipadic-mini/unk.def")),
    ("matrix.def", include_str!("../data/ipadic-mini/matrix.def")),
];

/// Write the committed sources into `dir`, created if it does not exist.
pub fn write_source(dir: &Path) {
    fs::create_dir_all(dir).expect("create the dictionary source directory");
    for (name, text) in SOURCES {
        fs::write(dir.join(name), text).unwrap_or_else(|error| panic!("write {name}: {error}"));
    }
}

/// Compile the source directory `source` into a fresh temporary directory
/// with lindera's builder.  A source the builder rejects panics with its error.
pub fn build(source: &Path) -> tempfile::TempDir {
    let output = tempfile::tempdir().expect("a temporary dictionary directory");
    DictionaryBuilder::new(Metadata::default())
        .build_dictionary(source, output.path())
        .expect("lindera builds the tiny dictionary");
    output
}

/// The committed `ipadic-mini`, built into a fresh temporary directory.
pub fn committed() -> tempfile::TempDir {
    let source = tempfile::tempdir().expect("a temporary source directory");
    write_source(source.path());
    build(source.path())
}
