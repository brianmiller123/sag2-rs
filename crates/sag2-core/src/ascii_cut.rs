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
/// A buffer is pure ASCII, and the table's pure-ASCII keys are exactly the
/// generated `ASCII_FREQ2`/`ASCII_FREQ3` lists: every key the blob holds is at
/// most three code points (`FREQ_MAX_CHARS`), so a buffer of four or more
/// bytes cannot be one, and none is a single byte
/// (`tests::no_ascii_dictionary_entry_is_one_byte`).  Debug builds ask the blob
/// as well and require the same answer, so a stale list, a moved key set or a
/// length arm that disagrees fails on every buffer a real corpus produces.
#[inline]
fn is_short_key(buffer: &str) -> bool {
    let known = match buffer.len() {
        2 => dict::ASCII_FREQ2.contains(&buffer),
        3 => dict::ASCII_FREQ3.contains(&buffer),
        _ => false,
    };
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

    /// The single-character fallback's frequency is 1 because no candidate of
    /// one byte can be a dictionary match: `ASCII_WORDS` holds every pure-ASCII
    /// entry of the certified dictionary, so a one-byte entry here would both
    /// change the fallback score and make the DAG match a single character.
    /// The same claim is what lets `flush` answer its one-byte case without
    /// asking the table.
    #[test]
    fn no_ascii_dictionary_entry_is_one_byte() {
        for (word, _) in dict::ASCII_WORDS {
            assert!(
                word.len() > 1,
                "the dictionary gained a one-byte ASCII word: {word:?}"
            );
        }
    }

    /// `is_short_key` — the flush buffer's replacement for the whole-buffer
    /// `dict::contains` query — must answer exactly what the blob answers.
    ///
    /// The equivalence it rests on is `dict::tests::
    /// the_short_ascii_key_lists_agree_with_the_blob` (the lists hold exactly
    /// the blob's pure-ASCII keys, checked over the whole 2-codepoint
    /// printable space and the whole 3-codepoint ASCII space), so this test
    /// pins the *dispatch*: both length arms, the "four bytes or more cannot
    /// be a key" arm, and the keys themselves.
    #[test]
    fn every_flush_buffer_is_answered_by_the_short_key_lists() {
        // Exhaustive over every 1- and 2-byte ASCII word (128² = 16 384), the
        // three-byte space of an alphabet holding the dictionary's own
        // characters (20³ = 8 000), and every key with one byte appended.
        let mut wrong = Vec::new();
        for first in 0_u8..128 {
            for second in 0_u8..128 {
                for length in 1..=3 {
                    let text = match length {
                        1 => [first, 0, 0],
                        2 => [first, second, 0],
                        _ => [first, second, b'+'],
                    };
                    let word = std::str::from_utf8(&text[..length]).expect("ASCII");
                    if is_short_key(word) != dict::contains(word) {
                        wrong.push(word.to_owned());
                    }
                }
            }
        }
        const ALPHABET: &[u8] = b"aAcC#+&0._-%\x00\x7f";
        for &first in ALPHABET {
            for &second in ALPHABET {
                for &third in ALPHABET {
                    let text = [first, second, third];
                    let word = std::str::from_utf8(&text).expect("ASCII");
                    if is_short_key(word) != dict::contains(word) {
                        wrong.push(word.to_owned());
                    }
                }
            }
        }
        for (key, _) in dict::ASCII_WORDS {
            for suffix in ["", "a", "a.", "a-", "a_", "ab", "abc"] {
                let word = format!("{key}{suffix}");
                if is_short_key(&word) != dict::contains(&word) {
                    wrong.push(word);
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "the short key list answered wrongly for {:?}",
            &wrong[..wrong.len().min(8)]
        );

        // Four bytes or more are answered "false" without a lookup, and the
        // blob agrees: the random words cover the patched finalseg's
        // separators, `%`, and the dictionary's own characters.
        const LONG_ALPHABET: &[u8] =
            b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._%-+&#";
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        let mut wrong = Vec::new();
        for _ in 0..20_000 {
            let length = 4 + (next() % 45) as usize;
            let mut word = String::with_capacity(length);
            for _ in 0..length {
                word.push(LONG_ALPHABET[(next() % LONG_ALPHABET.len() as u64) as usize] as char);
            }
            if is_short_key(&word) != dict::contains(&word) {
                wrong.push(word);
            }
        }
        assert!(
            wrong.is_empty(),
            "a buffer of four or more bytes was answered wrongly: {:?}",
            &wrong[..wrong.len().min(8)]
        );
    }
}
