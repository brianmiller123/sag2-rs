//! The Japanese segmenter against a lindera dictionary.
//!
//! Two dictionaries, two kinds of test:
//!
//! * **`ipadic-mini`, the default run.**  `tests/data/ipadic-mini/` is the
//!   committed source of a 19-word Japanese dictionary; the tests compile it
//!   into a temporary directory with lindera's own builder before they run
//!   (`tests/support/ipadic_mini.rs`), so
//!   `cargo test --features lindera --test lindera_dictionary` needs no
//!   downloaded dictionary.  The `the_tiny_dictionary_*` and
//!   `the_fingerprint_*` tests assert exact token lists: a dictionary that
//!   stops loading, a lattice that stops choosing the longest word or a
//!   pipeline that bypasses the segmenter each fails one of them.
//! * **full ipadic, `#[ignore]`d: `a_real_dictionary_*`.**  A compiled ipadic
//!   is ≈ 10.5 MB of artifacts, too large to commit, so these run only on
//!   request.  Point `SAG2_DICT_DIR` at a compiled ipadic directory and run
//!
//!   ```sh
//!   SAG2_DICT_DIR=/path/to/ipadic \
//!     cargo test --offline -p sag2-core --features lindera --test lindera_dictionary -- --ignored
//!   ```
//!
//!   The directory must hold the files lindera's filesystem loader reads:
//!   `metadata.json`, `char_def.bin`, `unk.bin`, `matrix.mtx`, `dict.trie`,
//!   `dict.valsidx`, `dict.vals`, `dict.wordsidx`, `dict.words`.

#![cfg(feature = "lindera")]

#[path = "support/ipadic_mini.rs"]
mod ipadic_mini;

use std::fs;
use std::io::Write as _;
use std::path::PathBuf;

use sag2_core::analysis::segment::lindera_seg::LinderaSegmenter;
use sag2_core::{tokenize_with_segmenter, DictionaryAnalysis, Language, Profile};

const SAMPLE: &str = "東京都に住んでいます。";

/// `SAMPLE` as the committed lexicon segments it.  `東京都` is one word although
/// `東京` and `都` are words too, `住ん` carries its `ん`, and the full stop is
/// no lexicon word: it comes out of the unknown-word table.
const SAMPLE_WORDS: [&str; 7] = ["東京都", "に", "住ん", "で", "い", "ます", "。"];

fn japanese() -> Profile {
    Profile::Multilingual {
        language: Language::Ja,
    }
}

fn dictionary_dir() -> PathBuf {
    std::env::var_os("SAG2_DICT_DIR")
        .map(PathBuf::from)
        .expect("set SAG2_DICT_DIR to a compiled lindera dictionary directory")
}

#[test]
fn the_tiny_dictionary_segments_the_sample_into_exact_words() {
    let dictionary = ipadic_mini::committed();
    let segmenter = LinderaSegmenter::open(dictionary.path()).expect("load the tiny dictionary");
    let tokens = segmenter.segment(SAMPLE).expect("segment");

    assert_eq!(tokens, SAMPLE_WORDS);
    // The tokens are the input's slices: nothing is dropped or duplicated.
    assert_eq!(tokens.concat(), SAMPLE);
    // The fingerprint is a stable identifier of the loaded dictionary.
    let fingerprint = LinderaSegmenter::fingerprint(dictionary.path()).expect("fingerprint");
    assert_eq!(fingerprint.len(), 64);
    assert_ne!(fingerprint, "none");
    assert_eq!(segmenter.dictionary_fingerprint(), fingerprint);
}

#[test]
fn the_tiny_dictionary_drives_the_profile_pipeline() {
    let dictionary_dir = ipadic_mini::committed();
    let profile = japanese();
    let dictionary = DictionaryAnalysis::resolve(profile, Some(dictionary_dir.path()))
        .expect("resolve the dictionary")
        .expect("the Japanese profile resolves one");
    let tokens = tokenize_with_segmenter(profile, SAMPLE, Some(&dictionary))
        .expect("tokenise with the dictionary");

    // The pipeline keeps the segmenter's words that carry content.
    assert_eq!(tokens, ["東京都", "に", "住ん", "で", "い", "ます"]);
    // The resolved fingerprint is what the index records: the directory's.
    assert_eq!(
        dictionary.fingerprint(),
        LinderaSegmenter::fingerprint(dictionary_dir.path()).expect("fingerprint")
    );
    // Without the dictionary the same profile is a typed error: the dictionary
    // path is the only Japanese pipeline, so a regression in the wiring cannot
    // hide behind a character-level fallback.
    let without = tokenize_with_segmenter(profile, SAMPLE, None);
    assert!(without.is_err(), "{without:?}");
}

#[test]
fn the_fingerprint_depends_on_the_contents_not_on_the_directory() {
    // The same source built twice: two directories, one fingerprint.
    let first = ipadic_mini::committed();
    let second = ipadic_mini::committed();
    assert_ne!(first.path(), second.path());
    let fingerprint = LinderaSegmenter::fingerprint(first.path()).expect("fingerprint");
    assert_eq!(
        LinderaSegmenter::fingerprint(second.path()).expect("fingerprint"),
        fingerprint,
        "the same contents in another directory"
    );

    // A changed word list is a different dictionary — and still a loadable
    // one, so the difference is the contents, not a failed build.
    let source = tempfile::tempdir().expect("temp dir");
    ipadic_mini::write_source(source.path());
    fs::OpenOptions::new()
        .append(true)
        .open(source.path().join("lex.csv"))
        .expect("open the word list")
        .write_all("鳥居,0,0,6000,名詞,一般,*,*,*,*,鳥居,トリイ,トリイ\n".as_bytes())
        .expect("append a word");
    let changed = ipadic_mini::build(source.path());
    assert_ne!(
        LinderaSegmenter::fingerprint(changed.path()).expect("fingerprint"),
        fingerprint,
        "one more word in the lexicon"
    );
    let segmenter = LinderaSegmenter::open(changed.path()).expect("load the changed dictionary");
    assert_eq!(segmenter.segment("鳥居").expect("segment"), ["鳥居"]);
}

#[test]
#[ignore = "needs a real ipadic directory in SAG2_DICT_DIR"]
fn a_real_dictionary_segments_into_words() {
    let segmenter = LinderaSegmenter::open(&dictionary_dir()).expect("load the dictionary");
    let tokens = segmenter.segment(SAMPLE).expect("segment");

    assert!(tokens.len() > 1, "{tokens:?}");
    assert!(tokens.iter().any(|token| token.chars().count() > 1));
    // The tokens are the input's slices: nothing is dropped or duplicated.
    assert_eq!(tokens.concat(), SAMPLE);
    // The fingerprint is a stable identifier of the loaded dictionary.
    let fingerprint = LinderaSegmenter::fingerprint(&dictionary_dir()).expect("fingerprint");
    assert_eq!(fingerprint.len(), 64);
    assert_ne!(fingerprint, "none");
}

#[test]
#[ignore = "needs a real ipadic directory in SAG2_DICT_DIR"]
fn a_real_dictionary_drives_the_profile_pipeline() {
    let profile = japanese();
    let dictionary = DictionaryAnalysis::resolve(profile, Some(&dictionary_dir()))
        .expect("resolve the dictionary")
        .expect("the Japanese profile resolves one");
    let tokens = tokenize_with_segmenter(profile, SAMPLE, Some(&dictionary))
        .expect("tokenise with the dictionary");

    assert!(tokens.len() > 1, "{tokens:?}");
    // The resolved fingerprint is what the index records.
    assert_eq!(dictionary.fingerprint().len(), 64);
    // Without the dictionary the same profile is a typed error: the dictionary
    // path is the only Japanese pipeline, so a regression in the wiring cannot
    // hide behind a character-level fallback.
    let without = tokenize_with_segmenter(profile, SAMPLE, None);
    assert!(without.is_err(), "{without:?}");
}
