//! The vendored Unicode tables are pinned by digest.
//!
//! `data/unicode/*.bin` is generated data (`sag2-unicode-tool`), not hand-edited
//! source: `data/PROVENANCE.md` records where each file comes from and
//! `src/unicode.rs` embeds it at compile time.  Editing one of those files
//! would change every token the crate emits without touching a line of Rust,
//! so the digests are asserted here instead of trusted.

use std::fs;
use std::path::Path;

use sha2::Digest;

/// `(file, sha256)` for every table `src/unicode.rs` embeds, as recorded in
/// `data/PROVENANCE.md`.
const TABLES: [(&str, &str); 13] = [
    (
        "lower.bin",
        "f71da8d2bc3ea70352cd84026ddda2f8f8a2bc7ae6aeaa8a74450aaf076f041e",
    ),
    (
        "casefold.bin",
        "abe2ee770b2f65ed4b7253042fe8f0262e80d64a2f97f17e4e2d5826c7520b02",
    ),
    (
        "combining.bin",
        "c09589f55002b71a7f55ac0b0b21c67250d65d00bd101e9cc690d71847720533",
    ),
    (
        "letters.bin",
        "b7942aedb1cb2a3a0204ed1df8a9eb06a04a3263f1528af52d4190e9d42b8935",
    ),
    (
        "numbers.bin",
        "5859e116da73fc314b4cd8086eef93540e32ee73212998d8ea3b8f9d39415c4f",
    ),
    (
        "uppercase.bin",
        "fcebc3d5ac8e382eb46ae5c232e836cd87c41e454c1f71d626e48b42f174371b",
    ),
    (
        "marks.bin",
        "a5fb8321c31b284023318bdb49e097ef94d1c626b6db42c75be50a12be25a4fe",
    ),
    (
        "cased.bin",
        "200d72f800f38cc0603f8f8a53756f4e3a2dabe0e6bfde3550bdfa8d4c6ec26f",
    ),
    (
        "case_ignorable.bin",
        "c0b4d8cc568e1d6eb9f7b330fee03706800ce8ca3b6ca782d35c9b52e86c2c8b",
    ),
    (
        "nfd.bin",
        "8cdb77c4e2b89c3fc801e04aa0820019b280b389173ac8ae09d31ee715ed393a",
    ),
    (
        "nfkd.bin",
        "f4b9b4c5833da4ee6c558c0c60f8f114723beaf821c57feb904f7cc17b1f5997",
    ),
    (
        "nfkc.bin",
        "5abf0fa6d38799fe4778fcb9178d6f36c5a3f64af7747ab0dc264b1537cf3365",
    ),
    (
        "compose.bin",
        "681bd579fe4669312a24edd195961a20b5a49552f57decce3472bd6d610eb8ab",
    ),
];

#[test]
fn the_vendored_unicode_tables_match_their_pinned_digests() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("data/unicode");
    let mut failures = Vec::new();
    for (file, expected) in TABLES {
        let path = directory.join(file);
        let bytes = fs::read(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let hex: String = sha2::Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if hex != expected {
            failures.push(format!("{}: {hex}, pinned {expected}", path.display()));
        }
    }
    assert!(
        failures.is_empty(),
        "vendored Unicode tables changed (regenerate with `cargo run -p \
         sag2-unicode-tool` and update data/PROVENANCE.md):\n{}",
        failures.join("\n")
    );
}
