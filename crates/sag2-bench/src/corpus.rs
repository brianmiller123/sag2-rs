//! Corpus inputs for `sag2-bench build`.
//!
//! Three forms:
//!
//! * **JSONL** - one object per line, `{"title": ..., "text": ..., "path"?,
//!   "idx"?}`.  The fingerprint is the SHA-256 of the file, exactly as
//!   `sag2-cli build` computes it.
//! * **directory** - every regular file below it, recursively, sorted by
//!   relative path.  The title is the file stem, `path` is the relative path,
//!   and the fingerprint is the SHA-256 of `relpath\0sha256(bytes)\n` over the
//!   sorted list: byte-identical to `sag2-cli` for any tree without directory
//!   symlinks; a symlink to a directory is read as a file instead of followed
//!   (it fails with "Is a directory") because following it can recurse forever.
//! * **synthetic** - [`Corpus::synthetic`], a deterministic corpus generated
//!   from `(docs, words, seed)` by a xorshift64* stream, so the same triple
//!   produces the same rows (and therefore the same counts) on every machine.
//!   The vocabulary is a fixed 2010 words, so `freq_keys` saturates there; see
//!   [`Corpus::synthetic`] for what that means for a report.
//!
//! The JSONL parser is a deliberate subset of JSON: every value must be a
//! string or `null`, unknown keys are ignored (as `serde` ignores them in
//! `sag2-cli`), a trailing comma before `}` is rejected (as `serde` rejects
//! it), and `\uXXXX` escapes are limited to the Basic Multilingual Plane - a
//! surrogate pair is reported as an error instead of being decoded.  `idx` is
//! carried into [`Document::idx`] exactly as `sag2-cli build` does, so a
//! bench-built index is row-interchangeable with a CLI-built one.
//!
//! SHA-256 is implemented here (about seventy lines, no `unsafe`) because
//! `sha2` is a dependency of `sag2-cli`, not of `sag2`, and this crate adds no
//! dependencies.  It is the FIPS 180-4 digest, so the fingerprints are
//! byte-compatible with the ones `sag2-cli build` records.

use std::fs;
use std::path::{Path, PathBuf};

use sag2::{Document, DocumentIdx};

/// Words in a synthetic document title.
const SYNTHETIC_TITLE_WORDS: usize = 4;

/// One corpus row.
pub struct Row {
    /// The document title.
    pub title: String,
    /// The document text.
    pub text: String,
    /// The relative path the index records, when the row has one.
    pub path: Option<String>,
    /// The row's `idx` shape: `None` = key absent, `Some(None)` = JSON null,
    /// `Some(Some(text))` = a present string.  `sag2.py:187` renders the first
    /// as the row position and the second as `str(None)` = `"None"`, so the
    /// parser must not collapse them.
    pub idx: Option<Option<String>>,
}

/// A loaded corpus and the fingerprint its index records.
pub struct Corpus {
    /// The value passed to `CorpusIndex::open` as `fingerprint`.
    pub fingerprint: String,
    /// The rows, in build order.
    pub docs: Vec<Row>,
}

impl Corpus {
    /// Load `input`, deciding between the JSONL and the directory form.
    pub fn load(input: &Path) -> Result<Corpus, String> {
        if input.is_dir() {
            Self::from_directory(input)
        } else if input.is_file() {
            Self::from_jsonl(input)
        } else {
            Err(format!("corpus input {} does not exist", input.display()))
        }
    }

    /// Generate `docs` documents of `words` tokens each from `seed`.
    ///
    /// The vocabulary is 2000 distinct lowercase ASCII words plus ten CJK
    /// words, so both the ASCII tokeniser and the CJK segmenter see their own
    /// kind of input.  That size is fixed rather than derived from `words`:
    /// `freq_keys` can never exceed 2010 and is already at that ceiling once
    /// `docs * words` reaches a few thousand tokens (200x60 = 12000 tokens
    /// yields 2008-2010 distinct terms).  Repetition is what a frequency-based
    /// index needs, so `freq_keys` is a determinism column, not a richness
    /// signal; report `documents * words` or `index_bytes` to describe scale.
    /// The generator is xorshift64*, not an RNG crate: identical
    /// `(docs, words, seed)` always produce identical rows.
    pub fn synthetic(docs: usize, words: usize, seed: u64) -> Corpus {
        let vocabulary = vocabulary();
        let mut stream = Xorshift64Star::new(seed);
        let mut rows = Vec::with_capacity(docs);
        for index in 0..docs {
            let title = (0..SYNTHETIC_TITLE_WORDS)
                .map(|_| pick(&vocabulary, &mut stream))
                .collect::<Vec<_>>()
                .join(" ");
            let text = (0..words)
                .map(|_| pick(&vocabulary, &mut stream))
                .collect::<Vec<_>>()
                .join(" ");
            rows.push(Row {
                title,
                text,
                path: Some(format!("doc-{index:04}.txt")),
                idx: None,
            });
        }
        Corpus {
            fingerprint: format!("synthetic:docs={docs},words={words},seed={seed}"),
            docs: rows,
        }
    }

    /// Borrow the rows as the documents the index build takes.
    pub fn documents(&self) -> Vec<Document<'_>> {
        self.docs
            .iter()
            .map(|row| Document {
                title: &row.title,
                text: &row.text,
                path: row.path.as_deref(),
                idx: match &row.idx {
                    None => DocumentIdx::Absent,
                    Some(None) => DocumentIdx::Null,
                    Some(Some(text)) => DocumentIdx::Text(text),
                },
            })
            .collect()
    }

    fn from_jsonl(input: &Path) -> Result<Corpus, String> {
        let bytes =
            fs::read(input).map_err(|error| format!("cannot read {}: {error}", input.display()))?;
        let fingerprint = sha256_hex(&bytes);
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("{} is not valid UTF-8", input.display()))?;
        let mut docs = Vec::new();
        for (line_number, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let row = parse_row(line)
                .map_err(|error| format!("{}:{}: {error}", input.display(), line_number + 1))?;
            docs.push(row);
        }
        if docs.is_empty() {
            return Err(format!(
                "{} holds no corpus rows (one JSON object per line)",
                input.display()
            ));
        }
        Ok(Corpus { fingerprint, docs })
    }

    fn from_directory(input: &Path) -> Result<Corpus, String> {
        let mut files = Vec::new();
        collect_files(input, &mut files)?;
        files.sort();
        if files.is_empty() {
            return Err(format!("{} holds no corpus files", input.display()));
        }
        // `relpath\0sha256(bytes)\n` over the sorted list, one digest for the
        // tree - the same construction `sag2-cli` uses.
        let mut fingerprint_input = Vec::new();
        let mut docs = Vec::with_capacity(files.len());
        for file in files {
            let bytes = fs::read(&file)
                .map_err(|error| format!("cannot read {}: {error}", file.display()))?;
            let relative = file
                .strip_prefix(input)
                .unwrap_or(&file)
                .to_string_lossy()
                .into_owned();
            let text = String::from_utf8(bytes.clone())
                .map_err(|_| format!("{} is not valid UTF-8", file.display()))?;
            fingerprint_input.extend_from_slice(relative.as_bytes());
            fingerprint_input.push(0);
            fingerprint_input.extend_from_slice(sha256_hex(&bytes).as_bytes());
            fingerprint_input.push(b'\n');
            let title = file
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .filter(|stem| !stem.is_empty())
                .unwrap_or_else(|| relative.clone());
            docs.push(Row {
                title,
                text,
                path: Some(relative),
                idx: None,
            });
        }
        Ok(Corpus {
            fingerprint: sha256_hex(&fingerprint_input),
            docs,
        })
    }
}

/// Every regular file below `directory`, recursively.
///
/// `DirEntry::file_type` reports a symlink as a symlink instead of following
/// it, so a symlink is never descended - not even one that points at a
/// directory - and a symlink cycle cannot recurse.  Such an entry is taken as
/// a file; reading a symlink to a directory then fails with "Is a directory"
/// rather than looping.
fn collect_files(directory: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(directory)
        .map_err(|error| format!("cannot list {}: {error}", directory.display()))?
        .collect::<Result<_, _>>()
        .map_err(|error| format!("cannot list {}: {error}", directory.display()))?;
    entries.sort_by_key(fs::DirEntry::path);
    for entry in entries {
        let file_type = entry
            .file_type()
            .map_err(|error| format!("cannot stat {}: {error}", entry.path().display()))?;
        if file_type.is_dir() {
            collect_files(&entry.path(), files)?;
        } else {
            files.push(entry.path());
        }
    }
    Ok(())
}

/// The synthetic vocabulary: 2000 distinct ASCII words (consonant, vowel,
/// consonant - injective by position) plus ten CJK words.
fn vocabulary() -> Vec<String> {
    const ONSETS: [char; 20] = [
        'b', 'c', 'd', 'f', 'g', 'h', 'j', 'k', 'l', 'm', 'n', 'p', 'r', 's', 't', 'v', 'w', 'x',
        'y', 'z',
    ];
    const VOWELS: [char; 5] = ['a', 'e', 'i', 'o', 'u'];
    const CJK: [&str; 10] = [
        "检索",
        "索引",
        "中文",
        "語料",
        "日本語",
        "検索",
        "데이터",
        "검색",
        "查询",
        "語彙",
    ];
    let mut vocabulary = Vec::with_capacity(ONSETS.len() * VOWELS.len() * ONSETS.len() + CJK.len());
    for onset in ONSETS {
        for vowel in VOWELS {
            for coda in ONSETS {
                vocabulary.push(format!("{onset}{vowel}{coda}"));
            }
        }
    }
    vocabulary.extend(CJK.iter().map(|word| (*word).to_owned()));
    vocabulary
}

/// xorshift64* (`state ^= state >> 12; state ^= state << 25; state ^=
/// state >> 27; state * 0x2545f4914f6cdd1d`), the generator the plan names.
struct Xorshift64Star {
    state: u64,
}

impl Xorshift64Star {
    fn new(seed: u64) -> Self {
        // xorshift64* has a fixed point at zero, so seed it away from there.
        Xorshift64Star {
            state: if seed == 0 {
                0x9e37_79b9_7f4a_7c15
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut value = self.state;
        value ^= value >> 12;
        value ^= value << 25;
        value ^= value >> 27;
        self.state = value;
        value.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next_u64() % bound as u64) as usize
    }
}

fn pick<'a>(vocabulary: &'a [String], stream: &mut Xorshift64Star) -> &'a str {
    &vocabulary[stream.below(vocabulary.len())]
}

/// Parse one JSONL row: a flat object whose values are strings or `null`.
///
/// A trailing comma before `}` is rejected: `serde` in `sag2-cli` rejects it
/// too, so the bench never accepts a corpus the real loader would refuse.
fn parse_row(line: &str) -> Result<Row, String> {
    let mut parser = JsonParser::new(line);
    let mut title = None;
    let mut text = None;
    let mut path = None;
    // Outer `None` = the key is absent; `Some(None)` = an explicit null.
    let mut idx: Option<Option<String>> = None;
    parser.skip_whitespace();
    parser.expect('{')?;
    parser.skip_whitespace();
    if !parser.next_if('}') {
        loop {
            let key = parser.string()?;
            parser.skip_whitespace();
            parser.expect(':')?;
            parser.skip_whitespace();
            let value = if parser.peek_char() == Some('n') {
                parser.expect('n')?;
                parser.literal("ull")?;
                None
            } else {
                Some(parser.string()?)
            };
            match key.as_str() {
                "title" => title = value,
                "text" => text = value,
                "path" => path = value,
                "idx" => idx = Some(value),
                // Unknown keys are ignored; `serde` accepts them too.
                _ => {}
            }
            parser.skip_whitespace();
            if parser.next_if('}') {
                break;
            }
            parser.expect(',')?;
            parser.skip_whitespace();
        }
    }
    parser.skip_whitespace();
    if parser.peek_char().is_some() {
        return Err("trailing characters after the object".to_owned());
    }
    Ok(Row {
        title: title.ok_or_else(|| "row lacks \"title\"".to_owned())?,
        text: text.ok_or_else(|| "row lacks \"text\"".to_owned())?,
        path,
        idx,
    })
}

/// A cursor over the subset of JSON a corpus row uses.
struct JsonParser<'a> {
    text: &'a str,
    position: usize,
}

impl<'a> JsonParser<'a> {
    fn new(text: &'a str) -> Self {
        JsonParser { text, position: 0 }
    }

    fn peek_char(&self) -> Option<char> {
        self.text[self.position..].chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let character = self.peek_char()?;
        self.position += character.len_utf8();
        Some(character)
    }

    fn next_if(&mut self, expected: char) -> bool {
        if self.peek_char() == Some(expected) {
            self.position += expected.len_utf8();
            true
        } else {
            false
        }
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek_char(), Some(' ' | '\t' | '\n' | '\r')) {
            self.position += 1;
        }
    }

    fn expect(&mut self, expected: char) -> Result<(), String> {
        match self.next_char() {
            Some(character) if character == expected => Ok(()),
            Some(character) => Err(format!("expected {expected:?}, found {character:?}")),
            None => Err(format!("expected {expected:?}, found end of line")),
        }
    }

    fn literal(&mut self, rest: &str) -> Result<(), String> {
        if self.text[self.position..].starts_with(rest) {
            self.position += rest.len();
            Ok(())
        } else {
            Err(format!(
                "expected \"null\", found {:?}",
                self.text[self.position..].trim()
            ))
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect('"')?;
        let mut out = String::new();
        loop {
            match self.next_char() {
                None => return Err("unterminated string".to_owned()),
                Some('"') => return Ok(out),
                Some('\\') => out.push(self.escape()?),
                Some(character) if (character as u32) < 0x20 => {
                    return Err(format!(
                        "control character U+{:04X} in string",
                        character as u32
                    ))
                }
                Some(character) => out.push(character),
            }
        }
    }

    fn escape(&mut self) -> Result<char, String> {
        match self.next_char() {
            Some('"') => Ok('"'),
            Some('\\') => Ok('\\'),
            Some('/') => Ok('/'),
            Some('b') => Ok('\u{8}'),
            Some('f') => Ok('\u{c}'),
            Some('n') => Ok('\n'),
            Some('r') => Ok('\r'),
            Some('t') => Ok('\t'),
            Some('u') => {
                let mut value = 0u32;
                for _ in 0..4 {
                    let digit = self
                        .next_char()
                        .ok_or_else(|| "truncated \\u escape".to_owned())?
                        .to_digit(16)
                        .ok_or_else(|| "\\u escape holds a non-hex digit".to_owned())?;
                    value = value * 16 + digit;
                }
                char::from_u32(value).ok_or_else(|| {
                    format!("\\u{value:04X} is a surrogate; surrogate pairs are not supported")
                })
            }
            Some(character) => Err(format!("unknown escape \\{character}")),
            None => Err("truncated escape".to_owned()),
        }
    }
}

/// The SHA-256 round constants (FIPS 180-4 §4.2.2).
const SHA256_ROUNDS: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// The SHA-256 digest of `bytes`, lowercase hex.
fn sha256_hex(bytes: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut message = Vec::with_capacity(bytes.len() + 72);
    message.extend_from_slice(bytes);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&(bytes.len() as u64).wrapping_mul(8).to_be_bytes());
    for block in message.as_chunks::<64>().0 {
        let mut words = [0u32; 64];
        for (word, chunk) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*chunk);
        }
        for index in 16..64 {
            let x = words[index - 15];
            let y = words[index - 2];
            let s0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let s1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }
        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];
        let mut f = state[5];
        let mut g = state[6];
        let mut h = state[7];
        for (index, round) in SHA256_ROUNDS.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(*round)
                .wrapping_add(words[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    let mut hex = String::with_capacity(64);
    for word in state {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::{parse_row, sha256_hex};

    /// FIPS 180-4 known answers, cross-checked against `sha256sum`.
    #[test]
    fn sha256_matches_fips_vectors() {
        for (input, expected) in [
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            // 56 bytes: the padding boundary (length field starts a new block).
            (
                "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            // 112 bytes: two 64-byte blocks.
            (
                "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu",
                "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
            ),
        ] {
            assert_eq!(sha256_hex(input.as_bytes()), expected, "sha256({input:?})");
        }
    }

    #[test]
    fn row_carries_idx_and_path() {
        let row = parse_row(r#"{"title":"t","text":"x","path":"a.txt","idx":"src_7"}"#)
            .expect("a complete row parses");
        assert_eq!(row.path.as_deref(), Some("a.txt"));
        assert_eq!(row.idx, Some(Some("src_7".to_owned())));
    }

    #[test]
    fn row_without_idx_leaves_it_none() {
        let row = parse_row(r#"{"title":"t","text":"x"}"#).expect("a row parses");
        assert!(row.idx.is_none(), "an absent key is not a present null");
    }

    #[test]
    fn an_explicit_null_idx_is_kept_apart_from_an_absent_key() {
        let row = parse_row(r#"{"title":"t","text":"x","idx":null}"#).expect("a row parses");
        assert_eq!(
            row.idx,
            Some(None),
            "a present null must not read as the absent-key fallback"
        );
    }

    #[test]
    fn trailing_comma_is_rejected_like_serde() {
        assert!(parse_row(r#"{"title":"a","text":"b",}"#).is_err());
        assert!(parse_row(r#"{"title":"a","text":"b" , }"#).is_err());
    }

    #[test]
    fn null_values_are_accepted() {
        let row = parse_row(r#"{"title":"t","text":"b","path":null}"#).expect("a row parses");
        assert_eq!(row.text, "b");
        assert!(row.path.is_none());
    }

    #[test]
    fn missing_title_or_text_is_rejected() {
        assert!(parse_row(r#"{"title":"t"}"#).is_err());
        assert!(parse_row(r#"{"text":"b"}"#).is_err());
    }

    /// The directory loader against the reference's tree walk (audit finding
    /// 017): the same tree and the same expectations as `sag2-cli`'s
    /// `corpus.rs`.
    #[cfg(unix)]
    mod directory {
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::path::{Path, PathBuf};

        use sha2::{Digest, Sha256};

        use super::super::Corpus;

        /// The bytes `a06__latest.txt` reads: it is a symlink to
        /// `Guide/nested/a04__detail.txt`, not a file of its own.
        const DETAIL: &str = "Detail, read under its own name and under a06.\n";

        /// `(relative path, bytes, is the symlink)` of every row in build
        /// order: the reference's rule for a tree walk
        /// (`build_enterprise_index.py:34`, `sorted(paths)`).  `pathlib`
        /// compares paths component by component, in code-point order
        /// (`PurePath.__lt__`) — which for UTF-8 names, on Linux, is also
        /// how `PathBuf` orders them — so `Guide` precedes `Guide-mirror`;
        /// whole-string order would not.
        const ROWS: [(&str, &str, bool); 7] = [
            (
                "Guide/a02__readme.txt",
                "Read this before the nested directories are walked.\n",
                false,
            ),
            (
                "Guide/a03__deep notes.txt",
                "A name with a space compares as one component.\n",
                false,
            ),
            ("Guide/nested/a04__detail.txt", DETAIL, false),
            (
                "Guide-mirror/a07__mirror.txt",
                "The mirror sorts after the guide: `Guide` precedes `Guide-mirror`.\n",
                false,
            ),
            (
                "a01__intro.txt",
                "The directory corpus begins here.\n",
                false,
            ),
            ("a06__latest.txt", DETAIL, true),
            ("文档/a05__说明.txt", "目录语料按路径分量排序。\n", false),
        ];

        /// A fresh directory under the system temp root, removed when dropped:
        /// the crate has no `tempfile` dependency.
        struct Scratch(PathBuf);

        impl Scratch {
            /// Named after this process and `name`; what an earlier process
            /// with the same id left behind is removed first.
            fn new(name: &str) -> Self {
                let path = std::env::temp_dir()
                    .join(format!("sag2-bench-corpus-{}-{name}", std::process::id()));
                if path.exists() {
                    fs::remove_dir_all(&path).expect("clear a leftover scratch directory");
                }
                fs::create_dir(&path).expect("create the scratch directory");
                Self(path)
            }

            fn documents(&self) -> PathBuf {
                self.0.join("documents")
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        /// `sha256` of `bytes`, lowercase hex, from `sha2` rather than this
        /// module's own implementation.
        fn digest(bytes: &[u8]) -> String {
            Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        }

        /// The documented formula over `rows` in order: the `sha256` of
        /// `relpath\0sha256(bytes)\n` for every row.
        fn fingerprint(rows: [(&str, &str, bool); 7]) -> String {
            let mut input = Vec::new();
            for (path, bytes, _) in rows {
                input.extend_from_slice(path.as_bytes());
                input.push(0);
                input.extend_from_slice(digest(bytes.as_bytes()).as_bytes());
                input.push(b'\n');
            }
            digest(&input)
        }

        /// Write [`ROWS`] below `documents`: six files and the symlink to one.
        fn write_tree(documents: &Path) {
            for (path, bytes, is_link) in ROWS {
                let file = documents.join(path);
                fs::create_dir_all(file.parent().expect("a file has a directory"))
                    .expect("create the directories");
                if is_link {
                    symlink("Guide/nested/a04__detail.txt", &file).expect("the file symlink");
                } else {
                    fs::write(&file, bytes).expect("write the file");
                }
            }
        }

        #[test]
        fn a_directory_loads_in_the_reference_order_with_a_content_fingerprint() {
            let first = Scratch::new("first");
            let documents = first.documents();
            write_tree(&documents);
            let corpus = Corpus::load(&documents).expect("the tree loads");

            // Seven rows, their relative paths in the reference's order.
            let paths: Vec<&str> = corpus
                .docs
                .iter()
                .map(|row| row.path.as_deref().expect("a directory row carries a path"))
                .collect();
            assert_eq!(paths, ROWS.map(|(path, _, _)| path));
            // The title is the file stem and the text the file's bytes: the
            // symlink row reads its target under its own path.
            for (row, (path, bytes, _)) in corpus.docs.iter().zip(ROWS) {
                let stem = Path::new(path).file_stem().expect("a stem");
                assert_eq!(row.title, stem.to_string_lossy(), "{path}");
                assert_eq!(row.text, bytes, "{path}");
            }
            // The fingerprint is the documented digest over exactly those rows.
            assert_eq!(corpus.fingerprint, fingerprint(ROWS));

            // It follows the tree, not its location: a changed nested file ...
            fs::write(
                documents.join("Guide/nested/a04__detail.txt"),
                "The detail was edited.\n",
            )
            .expect("rewrite the nested file");
            let edited = Corpus::load(&documents).expect("the edited tree loads");
            assert_ne!(edited.fingerprint, corpus.fingerprint);
            // ... and a file added under `Guide/nested/` each move it, ...
            fs::write(
                documents.join("Guide/nested/a08__added.txt"),
                "Added after the first load.\n",
            )
            .expect("add a nested file");
            let added = Corpus::load(&documents).expect("the enlarged tree loads");
            assert_ne!(added.fingerprint, edited.fingerprint);
            // ... and the same tree in another directory keeps it.
            let second = Scratch::new("second");
            let elsewhere = second.documents();
            write_tree(&elsewhere);
            let same_tree = Corpus::load(&elsewhere).expect("the second tree loads");
            assert_eq!(same_tree.fingerprint, corpus.fingerprint);
        }

        /// `collect_files` never descends a symlink: a link to a directory is
        /// taken as a file, and reading it fails with the OS's "Is a
        /// directory", naming the link.
        #[test]
        fn a_directory_symlink_is_not_followed_and_fails_as_a_file() {
            let scratch = Scratch::new("directory-link");
            let documents = scratch.documents();
            write_tree(&documents);
            symlink("Guide/nested", documents.join("shortcut")).expect("the directory symlink");

            let error = Corpus::load(&documents)
                .err()
                .expect("a tree with a directory symlink does not load");
            assert!(error.contains("Is a directory"), "{error}");
            assert!(error.contains("shortcut"), "{error}");
        }
    }
}
