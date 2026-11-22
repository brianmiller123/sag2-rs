//! The connected-ASCII half of the jieba cut (design §4.2).
//!
//! Python replaces `jieba.finalseg.re_skip` with
//! `([a-zA-Z0-9]+(?:[._-][a-zA-Z0-9]+)*%?)` (`sag2.py:45-48`), so every stretch
//! of ASCII that jieba's DAG cannot cover leaves `finalseg` as one atomic run:
//! a leftmost scan that stops at the first `%` (the `%` stays attached to the
//! run before it) and never crosses one.
//!
//! `jieba-rs` 0.7.4 ships finalseg with the *unpatched* skip pattern, which is
//! why this module reproduces the exact Python behaviour for pure-ASCII runs:
//! the DAG over the dictionary's ASCII entries, then the patched finalseg.  The
//! reference corpus has no per-character difference here; Gate D proves it.

use crate::dict;

/// `__cut_DAG` for one pure-ASCII run, including the patched `finalseg`.
pub(crate) fn cut_run(run: &str, out: &mut Vec<String>) {
    debug_assert!(run.is_ascii(), "imported runs are pure ASCII");
    let bytes = run.as_bytes();
    let length = bytes.len();
    if length == 0 {
        return;
    }

    // DAG[x] = ascending exclusive end offsets of dictionary words starting at
    // x, or the single-character fallback (Python `get_DAG`).
    let mut ends: Vec<Vec<usize>> = vec![Vec::new(); length];
    for start in 0..length {
        let suffix = &bytes[start..];
        for &(word, _) in dict::ASCII_WORDS {
            if suffix.starts_with(word.as_bytes()) {
                ends[start].push(start + word.len());
            }
        }
        if ends[start].is_empty() {
            ends[start].push(start + 1);
        }
    }

    // `calc`: `max((score, end))`, so on an equal score the larger end wins.
    let log_total = (dict::DICT_TOTAL as f64).ln();
    let mut route = vec![(0_f64, 0_usize); length + 1];
    for start in (0..length).rev() {
        let mut best = f64::NEG_INFINITY;
        let mut best_end = start + 1;
        for &end in &ends[start] {
            let frequency = dict::ascii_freq(&run[start..end]).unwrap_or(1);
            let score = (frequency as f64).ln() - log_total + route[end].0;
            if score > best || (score == best && end > best_end) {
                best = score;
                best_end = end;
            }
        }
        route[start] = (best, best_end);
    }

    let mut buffer = String::new();
    let mut position = 0_usize;
    while position < length {
        let end = route[position].1;
        if end - position == 1 {
            buffer.push_str(&run[position..end]);
        } else {
            flush(&mut buffer, out);
            out.push(run[position..end].to_owned());
        }
        position = end;
    }
    flush(&mut buffer, out);
}

/// The buffer flush of `__cut_DAG`.
fn flush(buffer: &mut String, out: &mut Vec<String>) {
    if buffer.is_empty() {
        return;
    }
    if buffer.len() == 1 {
        out.push(std::mem::take(buffer));
    } else if is_short_key(buffer) {
        out.extend(buffer.chars().map(|character| character.to_string()));
        buffer.clear();
    } else {
        finalseg(buffer, out);
        buffer.clear();
    }
}

/// Whether a flush buffer of two or more bytes is one of the short keys the
/// `FREQ` table stores — the question `dict::contains` answers, without the
/// anchor search.
///
/// **What the question is, and why it can be answered from two lists.**  A flush
/// buffer is pure ASCII, and every key the blob holds is at most three code
/// points (`FREQ_MAX_CHARS`), so a buffer of four or more bytes cannot be one;
/// the one- to three-byte ASCII keys are exactly the generated
/// `dict::ASCII_FREQ2`/`dict::ASCII_FREQ3` lists (no pure-ASCII key is one byte
/// — `tests::no_ascii_dictionary_entry_is_one_byte`), which
/// [`dict::ASCII_KEY_LISTS`] indexes by bucket.  The `2`/`3` literals below are
/// the constant index that keeps this hot path allocation- and call-free; they
/// have to agree with `dict::ASCII_KEY_BYTES`, which `build.rs` enforces (it
/// refuses to emit a pure-ASCII key the table cannot place) and
/// `tests::every_generated_bucket_is_reachable_through_the_flush_dispatch`
/// pins.
///
/// **Why the buffer is ASCII.**  `flush` is only reachable from [`cut_run`],
/// whose byte-indexed slices panic on a non-ASCII byte, so a non-ASCII buffer
/// cannot exist in release either; the precondition is load-bearing (a
/// non-ASCII three-byte word can be a key — every single-codepoint key is one),
/// and `debug_assert!` keeps it local.
///
/// **Guards.**  Debug builds ask `dict::contains` as well and require the same
/// answer.  On real input that can only catch a *false positive* (the corpora's
/// buffers are all misses), so the invariant in both directions — that the lists
/// hold exactly the blob's pure-ASCII keys — is
/// `dict::tests::the_short_ascii_key_lists_agree_with_the_blob`'s.
///
/// **Why the branch is kept.**  On a pure-ASCII run this arm is structurally
/// unreachable: a buffer starts at a position whose route step was one byte, a
/// one-byte step is the fallback (no pure-ASCII dictionary entry is one byte),
/// and the fallback is added only when no `ASCII_WORDS` entry matches there —
/// while every pure-ASCII `FREQ` key *is* an `ASCII_WORDS` entry.  It stays
/// because it is the question the reference asks (`dict::contains` in
/// `__cut_DAG`), and answering it from the lists is what removes the anchor
/// search.
#[inline]
fn is_short_key(buffer: &str) -> bool {
    let known = match buffer.len() {
        2 => dict::ASCII_KEY_LISTS[0].contains(&buffer),
        3 => dict::ASCII_KEY_LISTS[1].contains(&buffer),
        _ => false,
    };
    debug_assert!(
        buffer.is_ascii(),
        "flush buffers are pure ASCII: {buffer:?}"
    );
    debug_assert_eq!(
        known,
        dict::contains(buffer),
        "the short ASCII key list disagrees for {buffer:?}"
    );
    known
}

/// `finalseg.cut` for a pure-ASCII buffer under the patched skip pattern.
fn finalseg(buffer: &str, out: &mut Vec<String>) {
    let bytes = buffer.as_bytes();
    let length = bytes.len();
    let mut position = 0_usize;
    while position < length {
        if is_alphanumeric(bytes[position]) {
            let start = position;
            position += 1;
            while position < length && is_alphanumeric(bytes[position]) {
                position += 1;
            }
            loop {
                let connector = position < length && is_connector(bytes[position]);
                let next_is_alphanumeric =
                    position + 1 < length && is_alphanumeric(bytes[position + 1]);
                if !(connector && next_is_alphanumeric) {
                    break;
                }
                position += 2;
                while position < length && is_alphanumeric(bytes[position]) {
                    position += 1;
                }
            }
            if position < length && bytes[position] == b'%' {
                position += 1;
            }
            out.push(buffer[start..position].to_owned());
        } else {
            // `re.split` yields the text between matches whole.
            let start = position;
            while position < length && !is_alphanumeric(bytes[position]) {
                position += 1;
            }
            out.push(buffer[start..position].to_owned());
        }
    }
}

fn is_alphanumeric(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
}

fn is_connector(byte: u8) -> bool {
    matches!(byte, b'.' | b'_' | b'-')
}

#[cfg(test)]
mod tests {
    use super::is_short_key;
    use crate::dict;

    /// The single-character fallback is the only source of a one-byte route
    /// step, because no candidate of one byte can be a dictionary match:
    /// `ASCII_WORDS` holds every pure-ASCII entry of the certified dictionary,
    /// so a one-byte entry there would make the DAG match a single character
    /// and change the fallback score.  `flush`'s structural argument (a buffer
    /// starts where no word matched, and every pure-ASCII `FREQ` key is an
    /// `ASCII_WORDS` entry) leans on this.  `flush`'s own one-byte arm predates
    /// this change; what the test pins is the data invariant.
    #[test]
    fn no_ascii_dictionary_entry_is_one_byte() {
        for (word, _) in dict::ASCII_WORDS {
            assert!(
                word.len() > 1,
                "the dictionary gained a one-byte ASCII word: {word:?}"
            );
        }
    }

    /// `is_short_key` — the flush buffer's replacement for the
    /// whole-buffer `dict::contains` query — must answer exactly what the blob
    /// answers.
    ///
    /// The equivalence it rests on is
    /// `dict::tests::the_short_ascii_key_lists_agree_with_the_blob` (the lists
    /// hold exactly the blob's pure-ASCII keys, swept over the whole
    /// 2-codepoint printable space and the whole 3-codepoint ASCII space), so
    /// this test pins the *dispatch*: the 1-, 2- and 3-byte arms, the
    /// "four bytes or more cannot be a key" arm, and the keys themselves.
    /// It is also the only oracle in a release-profile run, where the product
    /// `debug_assert_eq!` is compiled out (`cargo test --release -p sag2-core
    /// --lib ascii_cut::tests::`).
    #[test]
    fn every_flush_buffer_is_answered_by_the_short_key_lists() {
        // The sweep sizes, from the literals that drive the loops:
        //   `BYTE_SPACE` 1-byte words + `BYTE_SPACE`² 2-byte words
        //   + `THREE_BYTE`³ 3-byte words
        //   + `ASCII_WORDS` × (1 + `SUFFIXES`) key forms
        //   + `RANDOM_WORDS` words of 4..=48 bytes.
        // `checked` must equal that sum, so editing an alphabet cannot leave a
        // stale count behind in this comment or in the report.
        const BYTE_SPACE: u8 = 128;
        // `[a-z0-9._%-]` (40) plus the characters every stored key is built
        // from (`C`, `#`, `+`), so all four keys are inside the 3-byte sweep.
        const THREE_BYTE: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789._%-C#+";
        const SUFFIXES: &[&str] = &["a", "aa", "a.", "a_", "a-", "abc"];
        const RANDOM_WORDS: usize = 20_000;
        let expected = usize::from(BYTE_SPACE)
            + usize::from(BYTE_SPACE).pow(2)
            + THREE_BYTE.len().pow(3)
            + dict::ASCII_WORDS.len() * (SUFFIXES.len() + 1)
            + RANDOM_WORDS;
        let mut checked = 0_usize;
        let mut wrong: Vec<String> = Vec::new();

        // Every 1-byte ASCII word (128).
        for first in 0..BYTE_SPACE {
            let bytes = [first];
            let word = std::str::from_utf8(&bytes).expect("ASCII bytes are UTF-8");
            checked += 1;
            if is_short_key(word) != dict::contains(word) {
                wrong.push(word.to_owned());
            }
        }
        // Every 2-byte ASCII word (128² = 16 384).
        for first in 0..BYTE_SPACE {
            for second in 0..BYTE_SPACE {
                let bytes = [first, second];
                let word = std::str::from_utf8(&bytes).expect("ASCII bytes are UTF-8");
                checked += 1;
                if is_short_key(word) != dict::contains(word) {
                    wrong.push(word.to_owned());
                }
            }
        }
        // The 3-byte space of the alphabet above (43³ = 79 507).
        for &first in THREE_BYTE {
            for &second in THREE_BYTE {
                for &third in THREE_BYTE {
                    let bytes = [first, second, third];
                    let word = std::str::from_utf8(&bytes).expect("ASCII bytes are UTF-8");
                    checked += 1;
                    if is_short_key(word) != dict::contains(word) {
                        wrong.push(word.to_owned());
                    }
                }
            }
        }
        // Every key, bare and with one suffix appended (5 × 7 = 35).
        for (key, _) in dict::ASCII_WORDS {
            for suffix in std::iter::once("").chain(SUFFIXES.iter().copied()) {
                let word = format!("{key}{suffix}");
                checked += 1;
                if is_short_key(&word) != dict::contains(&word) {
                    wrong.push(word);
                }
            }
        }
        // Four bytes or more are answered `false` without a lookup, and the
        // blob agrees; the random words carry the patched finalseg's
        // separators, `%` and the dictionary's own characters.
        const LONG_ALPHABET: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._%-+&#";
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        for _ in 0..RANDOM_WORDS {
            let length = 4 + (next() % 45) as usize;
            let mut word = String::with_capacity(length);
            for _ in 0..length {
                word.push(LONG_ALPHABET[(next() % LONG_ALPHABET.len() as u64) as usize] as char);
            }
            checked += 1;
            if is_short_key(&word) != dict::contains(&word) {
                wrong.push(word);
            }
        }

        assert_eq!(checked, expected, "the sweep did not run every case");
        assert!(
            wrong.is_empty(),
            "the short key list answered wrongly for {:?}",
            &wrong[..wrong.len().min(8)]
        );
    }

    /// The other dispatch site's side of the table contract (the same walk lives
    /// in `dict::tests::the_ascii_key_buckets_cover_every_emitted_list`): every
    /// bucket `dict::ASCII_KEY_BYTES` claims must be reachable through
    /// `is_short_key`, a miss of the same length must not be, and a length
    /// outside the table must be a miss.  A bucket added to the table without
    /// extending the `match` fails here, and `build.rs` refuses to emit a
    /// pure-ASCII key outside the table in the first place.
    #[test]
    fn every_generated_bucket_is_reachable_through_the_flush_dispatch() {
        for (bucket, &bytes) in dict::ASCII_KEY_BYTES.iter().enumerate() {
            for key in dict::ASCII_KEY_LISTS[bucket] {
                assert_eq!(key.len(), bytes, "{key:?} is filed under the wrong bucket");
                assert!(
                    is_short_key(key),
                    "{key:?} is unreachable through the flush dispatch"
                );
            }
            let miss = "a".repeat(bytes);
            assert!(!is_short_key(&miss), "{miss:?} answered as a key");
        }
        for bytes in 0..=8 {
            if dict::ASCII_KEY_BYTES.contains(&bytes) {
                continue;
            }
            let miss = "a".repeat(bytes);
            assert!(!is_short_key(&miss), "{miss:?} is outside the table");
        }
    }
}
