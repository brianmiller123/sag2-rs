//! Regenerates the compact Unicode tables `sag2-core` embeds.
//!
//! The crate's `src/unicode.rs` `include_bytes!`s the 13 files under
//! `crates/sag2-core/data/unicode/`; this tool is how those files are produced
//! from the exporter's exhaustive per-code-point tables.  It is the only code
//! that reads `golden/unicode_*.bin.gz`, so the published crate neither reaches
//! outside its own directory at build time nor needs `flate2`.
//!
//! ```sh
//! cargo run -p sag2-unicode-tool            # rewrite sag2-core/data/unicode/
//! cargo run -p sag2-unicode-tool -- /tmp/u  # write the same bytes elsewhere
//! ```
//!
//! The second form is the reproducibility check: the output must be
//! byte-identical to the committed files (`data/PROVENANCE.md` pins their
//! digests), so a regeneration diff is a hard failure, not a review note.
//!
//! `nfkc.bin` is deliberately not emitted: the runtime derives NFKC from
//! `nfkd.bin` + `compose.bin`, so the exporter's NFKC sparse table has no
//! consumer in the crate.

use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// `golden/unicode_*.bin.gz` covers every scalar value.
const CODEPOINTS: usize = 0x110000;

/// `(golden basename, magic tag, record width)` of a dense per-code-point table.
const LOWER: (&str, &[u8], usize) = ("unicode_lower", b"SAG2LOWR", 17);
const CASEFOLD: (&str, &[u8], usize) = ("unicode_casefold", b"SAG2CASE", 17);
const COMBINING: (&str, &[u8], usize) = ("unicode_combining", b"SAG2COMB", 5);
const CATEGORIES: (&str, &[u8], usize) = ("unicode_categories", b"SAG2CATE", 5);
const ALNUM: (&str, &[u8], usize) = ("unicode_alnum", b"SAG2ALNM", 5);
const SPARSE: [(&str, &[u8]); 3] = [
    ("unicode_nfd", b"SAG2NFDD"),
    ("unicode_nfkd", b"SAG2NFKD"),
    ("unicode_compose", b"SAG2COMP"),
];

fn main() {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let golden = crate_dir.join("../../golden");
    let out_dir = match env::args().nth(1) {
        Some(directory) => PathBuf::from(directory),
        None => crate_dir.join("../sag2-core/data/unicode"),
    };
    fs::create_dir_all(&out_dir)
        .unwrap_or_else(|error| panic!("cannot create {}: {error}", out_dir.display()));
    write_unicode_tables(&golden, &out_dir);
    println!("wrote the 13 compact tables to {}", out_dir.display());
}

fn gunzip(path: &Path) -> Vec<u8> {
    let compressed =
        fs::read(path).unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let mut data = Vec::new();
    flate2::read::GzDecoder::new(&compressed[..])
        .read_to_end(&mut data)
        .unwrap_or_else(|error| panic!("cannot decompress {}: {error}", path.display()));
    data
}

fn table_body<'a>(data: &'a [u8], magic: &[u8], width: usize, path: &Path) -> &'a [u8] {
    if data.len() < 8 || &data[..8] != magic {
        panic!(
            "{} does not start with the documented magic tag",
            path.display()
        );
    }
    let body = &data[8..];
    let expected = CODEPOINTS * width;
    if body.len() != expected {
        panic!(
            "{} holds {} record bytes, expected {expected}",
            path.display(),
            body.len()
        );
    }
    body
}

fn write_unicode_tables(golden: &Path, out_dir: &Path) {
    for (name, magic, width) in [LOWER, CASEFOLD] {
        let path = golden.join(format!("{name}.bin.gz"));
        let data = gunzip(&path);
        let body = table_body(&data, magic, width, &path);
        let mut sparse = Vec::new();
        let mut count = 0_u32;
        for cp in 0..CODEPOINTS {
            let base = cp * width;
            let length = body[base + 4] as usize;
            let identity = length == 1
                && u32::from_le_bytes(body[base + 5..base + 9].try_into().expect("mapping"))
                    as usize
                    == cp;
            if identity {
                continue;
            }
            sparse.extend_from_slice(&body[base..base + width]);
            count += 1;
        }
        let mut file = Vec::with_capacity(4 + sparse.len());
        file.extend_from_slice(&count.to_le_bytes());
        file.extend_from_slice(&sparse);
        let output = name.strip_prefix("unicode_").unwrap_or(name);
        fs::write(out_dir.join(format!("{output}.bin")), file).expect("write mapping table");
    }

    let (name, magic, width) = COMBINING;
    let path = golden.join(format!("{name}.bin.gz"));
    let data = gunzip(&path);
    let body = table_body(&data, magic, width, &path);
    let mut sparse = Vec::new();
    let mut count = 0_u32;
    for cp in 0..CODEPOINTS {
        let class = body[cp * 5 + 4];
        if class != 0 {
            sparse.extend_from_slice(&body[cp * 5..cp * 5 + 5]);
            count += 1;
        }
    }
    let mut file = Vec::with_capacity(4 + sparse.len());
    file.extend_from_slice(&count.to_le_bytes());
    file.extend_from_slice(&sparse);
    fs::write(out_dir.join("combining.bin"), file).expect("write combining table");

    let (name, magic, width) = CATEGORIES;
    let path = golden.join(format!("{name}.bin.gz"));
    let data = gunzip(&path);
    let body = table_body(&data, magic, width, &path);
    let mut bitsets = [
        vec![0_u8; CODEPOINTS / 8],
        vec![0_u8; CODEPOINTS / 8],
        vec![0_u8; CODEPOINTS / 8],
        vec![0_u8; CODEPOINTS / 8],
        vec![0_u8; CODEPOINTS / 8],
        vec![0_u8; CODEPOINTS / 8],
    ];
    for cp in 0..CODEPOINTS {
        let mask = body[cp * 5 + 4];
        for (bit, bitset) in bitsets.iter_mut().enumerate() {
            if mask & (1 << bit) != 0 {
                bitset[cp / 8] |= 1 << (cp % 8);
            }
        }
    }
    for (name, bitset) in [
        "letters",
        "numbers",
        "uppercase",
        "marks",
        "cased",
        "case_ignorable",
    ]
    .iter()
    .zip(bitsets.iter())
    {
        fs::write(out_dir.join(format!("{name}.bin")), bitset).expect("write category bitset");
    }

    // `alnum.bin` is its own dense table (not a category mask bit): it is
    // CPython's `str.isalnum()`, which `diversity_tokens` needs while the
    // category tables stay `regex`-derived for the `\b` boundaries.
    let (name, magic, width) = ALNUM;
    let path = golden.join(format!("{name}.bin.gz"));
    let data = gunzip(&path);
    let body = table_body(&data, magic, width, &path);
    let mut alnum = vec![0_u8; CODEPOINTS / 8];
    for cp in 0..CODEPOINTS {
        if body[cp * width + 4] != 0 {
            alnum[cp / 8] |= 1 << (cp % 8);
        }
    }
    fs::write(out_dir.join("alnum.bin"), alnum).expect("write alnum bitset");

    // Sparse tables keep the exporter's own header: the runtime walks them by
    // stride, so no generated Rust source is needed.
    for (name, magic) in SPARSE {
        let path = golden.join(format!("{name}.bin.gz"));
        let data = gunzip(&path);
        if data.len() < 8 || &data[..8] != magic {
            panic!(
                "{} does not start with the documented magic tag",
                path.display()
            );
        }
        let output = name.strip_prefix("unicode_").unwrap_or(name);
        fs::write(out_dir.join(format!("{output}.bin")), &data[8..]).expect("write sparse table");
    }
}
