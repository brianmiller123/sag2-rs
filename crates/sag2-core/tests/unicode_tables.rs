//! The vendored Unicode tables are pinned by digest.
//!
//! `data/unicode/*.bin` is generated data (`sag2-unicode-tool`), not hand-edited
//! source: `data/PROVENANCE.md` records where each file comes from, this file
//! pins its digest, and `src/unicode.rs` embeds it at compile time.  The three
//! must agree in both directions — a file nothing embeds is dead weight in the
//! package, a missing pin lets an edit through, and a stale provenance table
//! describes a crate that no longer exists.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::Digest;

/// `(file, sha256)` for every table `src/unicode.rs` embeds.
const TABLES: [(&str, &str); 12] = [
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
        "compose.bin",
        "681bd579fe4669312a24edd195961a20b5a49552f57decce3472bd6d610eb8ab",
    ),
];

fn table_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("data/unicode")
}

fn sha256_hex(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The `(file, sha256)` rows of `data/PROVENANCE.md`'s `unicode/*.bin` table.
fn provenance_pins() -> BTreeMap<String, String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("data/PROVENANCE.md");
    let text = fs::read_to_string(&path).expect("data/PROVENANCE.md is committed");
    let mut pins = BTreeMap::new();
    let mut in_section = false;
    for line in text.lines() {
        if line.starts_with("# ") {
            in_section = line.contains("unicode/*.bin");
            continue;
        }
        if !in_section {
            continue;
        }
        // `| `file.bin` | 24,365 | `sha256` |`
        let Some(row) = line.strip_prefix("| `") else {
            continue;
        };
        let cells: Vec<&str> = row.split('|').collect();
        if cells.len() < 3 {
            continue;
        }
        let file = cells[0].trim().trim_end_matches('`');
        let digest = cells[2].trim().trim_matches('`');
        if digest.len() == 64
            && digest
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        {
            pins.insert(file.to_owned(), digest.to_owned());
        }
    }
    pins
}

#[test]
fn the_vendored_unicode_tables_match_their_pinned_digests() {
    let directory = table_dir();
    let mut failures = Vec::new();
    for (file, expected) in TABLES {
        let path = directory.join(file);
        let bytes = fs::read(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let found = sha256_hex(&bytes);
        if found != expected {
            failures.push(format!("{file}: {found}, pinned {expected}"));
        }
    }
    assert!(
        failures.is_empty(),
        "the vendored tables changed (regenerate with `cargo run -p sag2-unicode-tool`, \
         then update TABLES here and data/PROVENANCE.md):\n{}",
        failures.join("\n")
    );
}

#[test]
fn data_unicode_holds_exactly_the_pinned_tables() {
    let directory = table_dir();
    let mut shipped: Vec<String> = fs::read_dir(&directory)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", directory.display()))
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .into_string()
                .expect("table names are UTF-8")
        })
        .collect();
    shipped.sort();
    let mut pinned: Vec<&str> = TABLES.iter().map(|(file, _)| *file).collect();
    pinned.sort();
    let extras: Vec<&String> = shipped
        .iter()
        .filter(|name| !pinned.contains(&name.as_str()))
        .collect();
    let missing: Vec<&&str> = pinned
        .iter()
        .filter(|file| !shipped.iter().any(|name| name == *file))
        .collect();
    assert!(
        extras.is_empty() && missing.is_empty(),
        "data/unicode/ and the pin list disagree: extras {extras:?}, missing {missing:?}. \
         Delete a stray table (nothing `include_bytes!`s it, so it is only package \
         weight) or add the new one to TABLES here and to data/PROVENANCE.md."
    );
}

#[test]
fn the_pinned_digests_agree_with_provenance_md() {
    let documented = provenance_pins();
    let mut failures = Vec::new();
    for (file, digest) in TABLES {
        match documented.get(file) {
            Some(pinned) if pinned == digest => {}
            Some(pinned) => failures.push(format!(
                "{file}: tests/unicode_tables.rs says {digest}, data/PROVENANCE.md says {pinned}"
            )),
            None => failures.push(format!("{file}: no row in the data/PROVENANCE.md table")),
        }
    }
    for file in documented.keys() {
        if !TABLES.iter().any(|(pinned, _)| *pinned == file.as_str()) {
            failures.push(format!(
                "{file}: documented in data/PROVENANCE.md but not pinned in tests/unicode_tables.rs"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "tests/unicode_tables.rs and data/PROVENANCE.md disagree — fix whichever side is \
         stale (regenerate first if the table bytes changed):\n{}",
        failures.join("\n")
    );
}
