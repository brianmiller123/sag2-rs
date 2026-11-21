//! The vendored Unicode tables are pinned by digest.
//!
//! `data/unicode/*.bin` is generated data (`sag2-unicode-tool`), not hand-edited
//! source.  Four things must agree, and this file checks all four directions:
//!
//! * every table `src/unicode.rs` embeds has a digest pin here,
//! * every pin has a file on disk whose bytes hash to it,
//! * `data/unicode/` holds exactly those tables and nothing else (a file nothing
//!   `include_bytes!`s is only package weight — the `nfkc.bin` class),
//! * the digest table in `data/PROVENANCE.md` says the same thing, row for row,
//!   including the rows it cannot parse.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::Digest;

/// `(file, sha256)` for every table `src/unicode.rs` embeds.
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
        "alnum.bin",
        "acab70133e387f38649d26352dc07cb83e80b2e57527baa7170fcbb4c264bcdc",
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

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.chars().all(|character| character.is_ascii_hexdigit())
}

/// The `unicode/*.bin` rows of `data/PROVENANCE.md`.
///
/// The parse is deliberately lossy-free: a row that starts like a table row but
/// does not have the documented shape, and a name that appears twice, are both
/// reported, so the doc↔pin check cannot pass by ignoring what it cannot read.
#[derive(Default)]
struct Pins {
    map: BTreeMap<String, String>,
    unparsed: Vec<String>,
    duplicates: Vec<String>,
}

fn provenance_pins() -> Pins {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("data/PROVENANCE.md");
    let text = fs::read_to_string(&path).expect("data/PROVENANCE.md is committed");
    let mut pins = Pins::default();
    let mut in_section = false;
    let mut in_table = false;
    for line in text.lines() {
        // Any heading — `#` or `##` — ends the section the digest table lives in.
        if line.starts_with('#') {
            in_section = line.contains("unicode/*.bin");
            in_table = false;
            continue;
        }
        if !in_section {
            continue;
        }
        if !in_table {
            // Anchor on the table's own header, so the `| field | value |` table
            // above it stays out and a row written without backticks is still
            // recognised as a row.
            in_table = table_cells(line) == ["file", "bytes", "sha256"];
            continue;
        }
        if !line.trim_start().starts_with('|') {
            // The table ended at the first non-row line.
            in_table = false;
            continue;
        }
        let cells = table_cells(line);
        if is_separator(&cells) {
            continue;
        }
        let file = cells.first().map(String::as_str).unwrap_or_default();
        let digest = cells.get(2).map(String::as_str).unwrap_or_default();
        if cells.len() != 3 || file.is_empty() || !is_sha256(digest) {
            pins.unparsed.push(line.to_owned());
            continue;
        }
        if pins
            .map
            .insert(file.to_owned(), digest.to_owned())
            .is_some()
        {
            pins.duplicates.push(file.to_owned());
        }
    }
    pins
}

/// One Markdown row's cells, without the outer pipes and with the backticks
/// trimmed, so the same shape check covers a code-formatted and a bare cell.
fn table_cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|cell| cell.trim().trim_matches('`').trim().to_owned())
        .collect()
}

/// `| --- | --- | --- |`, which every Markdown table puts under its header.
fn is_separator(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|cell| !cell.is_empty() && cell.chars().all(|c| c == '-' || c == ':'))
}

/// The `table!("<file>")` arguments `src/unicode.rs` embeds.
fn embedded_tables() -> Vec<String> {
    let source = include_str!("../src/unicode.rs");
    let needle = "table!(\"";
    let mut names = Vec::new();
    let mut rest = source;
    while let Some(start) = rest.find(needle) {
        rest = &rest[start + needle.len()..];
        let Some(end) = rest.find('"') else {
            break;
        };
        names.push(rest[..end].to_owned());
        rest = &rest[end..];
    }
    names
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
fn the_pin_list_matches_the_statics_in_src_unicode_rs() {
    let mut embedded = embedded_tables();
    embedded.sort();
    let mut pinned: Vec<&str> = TABLES.iter().map(|(file, _)| *file).collect();
    pinned.sort();
    assert!(
        embedded == pinned,
        "src/unicode.rs embeds {embedded:?} but tests/unicode_tables.rs pins {pinned:?} — \
         a pinned table with no `table!` static is package weight, and a static with no \
         pin is unverified; fix whichever side is missing the entry"
    );
}

#[test]
fn data_unicode_holds_exactly_the_pinned_tables() {
    let directory = table_dir();
    let mut shipped: Vec<String> = Vec::new();
    let mut unexpected: Vec<String> = Vec::new();
    for entry in fs::read_dir(&directory)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", directory.display()))
    {
        let entry = entry.expect("directory entry");
        let name = entry.file_name();
        match name.into_string() {
            Ok(name) if name.ends_with(".bin") && entry.path().is_file() => shipped.push(name),
            Ok(name) => unexpected.push(name),
            Err(name) => unexpected.push(name.to_string_lossy().into_owned()),
        }
    }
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
        unexpected.is_empty() && extras.is_empty() && missing.is_empty(),
        "data/unicode/ must hold exactly the pinned `.bin` tables.\n\
         unexpected entries (not `.bin` files — move or delete them): {unexpected:?}\n\
         stray tables (a `.bin` nothing `include_bytes!`s — delete it or pin it): {extras:?}\n\
         missing tables (pinned but absent): {missing:?}"
    );
}

#[test]
fn the_pinned_digests_agree_with_provenance_md() {
    let pins = provenance_pins();
    let mut failures = Vec::new();
    for line in &pins.unparsed {
        failures.push(format!(
            "unreadable row {line:?} — every `| ` row in that table must read \
             `| `file.bin` | bytes | `64 hex digits` |`"
        ));
    }
    for file in &pins.duplicates {
        failures.push(format!("{file}: listed twice in data/PROVENANCE.md"));
    }
    for (file, digest) in TABLES {
        match pins.map.get(file) {
            Some(pinned) if pinned == digest => {}
            Some(pinned) => failures.push(format!(
                "{file}: tests/unicode_tables.rs says {digest}, data/PROVENANCE.md says {pinned}"
            )),
            None => failures.push(format!("{file}: no row in the data/PROVENANCE.md table")),
        }
    }
    for file in pins.map.keys() {
        if !TABLES.iter().any(|(pinned, _)| *pinned == file.as_str()) {
            failures.push(format!(
                "{file}: documented in data/PROVENANCE.md but not pinned in tests/unicode_tables.rs"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "tests/unicode_tables.rs and data/PROVENANCE.md disagree ({} rows parsed) — fix \
         whichever side is stale, after regenerating if the table bytes changed:\n{}",
        pins.map.len(),
        failures.join("\n")
    );
}
