//! The vendored jieba `dict.txt` is pinned by length and digest.
//!
//! `build.rs` regenerates the `FREQ` blob and the dictionary-word constants
//! from whatever bytes `data/dict.txt` holds, and `tokenize` embeds the same
//! bytes, so a replaced or edited dictionary would move the certified tokenizer
//! without a word from the compiler.  `data/PROVENANCE.md` records the certified
//! file in its first `| field | value |` table; this file reads that table's
//! `sha256` and `bytes` rows and checks the committed bytes against them.  A
//! row it cannot read fails the test: the pin may not pass by ignoring what it
//! cannot parse, the rule the Unicode pins follow (`unicode_tables.rs`).

use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

/// The `sha256` and `bytes` rows of the `dict.txt` table in `data/PROVENANCE.md`.
#[derive(Debug, Eq, PartialEq)]
struct Pin {
    sha256: String,
    bytes: u64,
}

/// The certified digest, as `data/PROVENANCE.md` writes it.
const DIGEST: &str = "7197c3211ddd98962b036cdf40324d1ea2bfaa12bd028e68faa70111a88e12a8";

/// The `dict.txt` table with `rows` under its header, in the shape
/// `data/PROVENANCE.md` gives it.
fn table(rows: &str) -> String {
    format!(
        "# Third-party data: jieba `dict.txt`\n\n\
         | field | value |\n| --- | --- |\n\
         | source | `site-packages/jieba/dict.txt` |\n{rows}"
    )
}

/// A well-formed set of rows: the pin the reader must return.
const PIN_ROWS: &str = "| sha256 | `7197c3211ddd98962b036cdf40324d1ea2bfaa12bd028e68faa70111a88e12a8` |\n| bytes | 5,071,852 |\n| lines | 349,046 |\n";

#[test]
fn the_vendored_dict_txt_matches_its_pinned_length_and_digest() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("data/PROVENANCE.md");
    let text = fs::read_to_string(&path).expect("data/PROVENANCE.md is committed");
    let pin = dict_pin(&text).unwrap_or_else(|problems| {
        panic!(
            "data/PROVENANCE.md does not pin dict.txt:\n{}",
            problems.join("\n")
        )
    });
    let bytes = include_bytes!("../data/dict.txt");

    assert_eq!(
        bytes.len(),
        pin.bytes as usize,
        "data/dict.txt is {} bytes; PROVENANCE.md pins {}",
        bytes.len(),
        pin.bytes
    );
    assert_eq!(
        format!("{:x}", Sha256::digest(bytes)),
        pin.sha256,
        "data/dict.txt is not the certified jieba 0.42.1 dictionary (design §4.3)"
    );
}

#[test]
fn the_reader_takes_the_sha256_and_bytes_rows_of_the_dict_txt_table() {
    assert_eq!(
        dict_pin(&table(PIN_ROWS)),
        Ok(Pin {
            sha256: DIGEST.to_owned(),
            bytes: 5_071_852,
        })
    );
}

#[test]
fn a_missing_section_or_table_is_no_pin() {
    // No section: a document without a heading that names `dict.txt`.
    let other_section = format!(
        "# Generated data: `unicode/*.bin`\n\n| field | value |\n| --- | --- |\n{PIN_ROWS}"
    );
    assert!(
        dict_pin(&other_section).is_err(),
        "a table under another heading is no pin"
    );
    // No table in the section.
    let no_table = "# Third-party data: jieba `dict.txt`\n\nNo table here.\n";
    assert!(
        dict_pin(no_table).is_err(),
        "a section without the table is no pin"
    );
}

#[test]
fn an_unparsable_or_missing_row_is_no_pin() {
    let digest_row = format!("| sha256 | `{DIGEST}` |\n");
    let second_digest_row = format!("| sha256 | `{:064x}` |\n", 0);
    for (rows, what) in [
        ("| bytes | 5,071,852 |\n".to_owned(), "no sha256 row"),
        (digest_row.clone(), "no bytes row"),
        (
            format!("| sha256 | `{DIGEST}` | extra |\n| bytes | 5,071,852 |\n"),
            "a row with three cells",
        ),
        (
            format!("{digest_row}{second_digest_row}| bytes | 5,071,852 |\n"),
            "a duplicate sha256 row",
        ),
    ] {
        assert!(dict_pin(&table(&rows)).is_err(), "{what}");
    }
}

#[test]
fn a_malformed_digest_or_byte_count_is_no_pin() {
    for (rows, what) in [
        (
            format!("| sha256 | `{DIGEST}0` |\n| bytes | 5,071,852 |\n"),
            "not a SHA-256 digest",
        ),
        (
            format!("| sha256 | `{DIGEST}` |\n| bytes | about five MB |\n"),
            "not a byte count",
        ),
    ] {
        assert!(dict_pin(&table(&rows)).is_err(), "{what}");
    }
}

/// Read the `dict.txt` pin out of `text`, the content of `data/PROVENANCE.md`.
///
/// The pin lives in the `| field | value |` table under a heading that names
/// `dict.txt` and not the Unicode tables; the section ends at the next heading
/// and the table at its first line that is not a row.  Every problem is
/// collected: no such section or no table in it, a row that is not two cells,
/// a `sha256` or `bytes` row that is missing, duplicated or malformed.  The
/// other rows (`source`, `lines`) document the file; nothing here pins them.
fn dict_pin(text: &str) -> Result<Pin, Vec<String>> {
    let mut rows = Vec::new();
    let mut problems = Vec::new();
    let mut in_section = false;
    let mut in_table = false;
    let mut seen_table = false;
    for line in text.lines() {
        // Any heading — `#` or `##` — ends the section the table lives in.
        if line.starts_with('#') {
            in_section = line.contains("dict.txt") && !line.contains("unicode/*.bin");
            in_table = false;
            continue;
        }
        if !in_section {
            continue;
        }
        let cells = table_cells(line);
        if !in_table {
            // Anchor on the table's own header, so prose and other tables
            // stay out.
            in_table = cells == ["field", "value"];
            seen_table |= in_table;
            continue;
        }
        if !line.trim_start().starts_with('|') {
            // The table ended at the first non-row line.
            in_table = false;
        } else if !is_separator(&cells) {
            match cells.as_slice() {
                [field, value] => rows.push((field.to_owned(), value.to_owned())),
                _ => problems.push(format!("unparsable row: {}", line.trim())),
            }
        }
    }
    if !seen_table {
        problems
            .push("no `| field | value |` table under a heading that names `dict.txt`".to_owned());
    }

    let mut sha256 = None;
    let mut bytes = None;
    for (field, value) in rows {
        match field.as_str() {
            "sha256" if is_sha256(&value) => record(&mut sha256, value, &mut problems, "sha256"),
            "sha256" => problems.push(format!("`sha256` is not a SHA-256 hex digest: {value}")),
            "bytes" => match parse_bytes(&value) {
                Some(count) => record(&mut bytes, count, &mut problems, "bytes"),
                None => problems.push(format!("`bytes` is not a byte count: {value}")),
            },
            _ => {}
        }
    }
    for (name, missing) in [("sha256", sha256.is_none()), ("bytes", bytes.is_none())] {
        if missing {
            problems.push(format!("the table has no readable `{name}` row"));
        }
    }
    match (problems.is_empty(), sha256, bytes) {
        (true, Some(sha256), Some(bytes)) => Ok(Pin { sha256, bytes }),
        _ => Err(problems),
    }
}

/// Put `value` in `slot`, or report a second `row` of the same name.
fn record<T>(slot: &mut Option<T>, value: T, problems: &mut Vec<String>, row: &str) {
    if slot.replace(value).is_some() {
        problems.push(format!("duplicate `{row}` row"));
    }
}

/// A byte count as `PROVENANCE.md` writes it: digits in comma-separated groups.
fn parse_bytes(value: &str) -> Option<u64> {
    let digits: String = value.chars().filter(|c| *c != ',').collect();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One Markdown row's cells, without the outer pipes and with the backticks
/// trimmed, so a code-formatted and a bare cell read the same.
fn table_cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|cell| cell.trim().trim_matches('`').trim().to_owned())
        .collect()
}

/// `| --- | --- |`, which every Markdown table puts under its header.
fn is_separator(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells
            .iter()
            .all(|cell| !cell.is_empty() && cell.chars().all(|c| c == '-' || c == ':'))
}
