//! The §4.3 deterministic FREQ table.
//!
//! `build.rs` extracts the codepoint-length <= 3 dictionary entries into a
//! sorted, NUL-separated blob with one `u32` anchor every 64 entries.  Rule 5
//! of design §4.1 only asks whether a 2- or 3-codepoint substring is in jieba's
//! `FREQ` with a positive frequency, so membership is all this table stores.
//!
//! Lookup is allocation-free: binary search over ~4 000 anchors, then a linear
//! scan of at most 64 NUL-terminated entries.  A window whose code points are
//! all ASCII never reaches that search: it has a one-byte-per-code-point
//! encoding, so the answer is "is the window one of the short ASCII keys", and
//! `build.rs` emits those keys from the same filter the blob uses.

include!(concat!(env!("OUT_DIR"), "/dict_consts.rs"));

static FREQ_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/freq.bin"));
static FREQ_ANCHORS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/freq_anchors.bin"));

/// The entry starting at `offset` and the offset of the next entry.
fn entry(offset: usize) -> (&'static [u8], usize) {
    let tail = &FREQ_BLOB[offset..];
    let length = tail
        .iter()
        .position(|byte| *byte == 0)
        .expect("freq blob entries are NUL terminated");
    (&tail[..length], offset + length + 1)
}

fn anchor(index: usize) -> usize {
    let at = index * 4;
    u32::from_le_bytes(
        FREQ_ANCHORS[at..at + 4]
            .try_into()
            .expect("freq anchor record"),
    ) as usize
}

fn contains_bytes(word: &[u8]) -> bool {
    let anchor_count = FREQ_ENTRIES.div_ceil(ANCHOR_EVERY);
    // First anchor whose entry sorts at or after `word`.
    let mut low = 0_usize;
    let mut high = anchor_count;
    while low < high {
        let middle = (low + high) / 2;
        if entry(anchor(middle)).0 < word {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    // The entry is in the window ending at `low` (when it lands before that
    // anchor's own entry) or in the window starting at `low` (when it *is*
    // that anchor's entry).  Both have to be scanned: an anchor's own entry is
    // the first one the binary search reports as `>= word`, so a
    // previous-window-only scan drops every 64th entry.
    let window_start = low.saturating_sub(1) * ANCHOR_EVERY;
    let window_end = ((low + 1) * ANCHOR_EVERY).min(FREQ_ENTRIES);
    let mut offset = anchor(window_start / ANCHOR_EVERY);
    for _ in window_start..window_end {
        let (candidate, next) = entry(offset);
        if candidate == word {
            return true;
        }
        offset = next;
    }
    false
}

/// `TOKENIZER.FREQ.get(word, 0) > 0` for one word.
pub fn contains(word: &str) -> bool {
    contains_bytes(word.as_bytes())
}

/// Every entry the table stores, in its own byte order (`str` order).
///
/// Gate D compares this set against the reference's short `TOKENIZER.FREQ`
/// keys, so a change to the table generation cannot hide: the whole 257k-entry
/// set is checked, not a tokenizer sample.  Membership *lookups* are covered
/// separately by that gate's anchor-position check.
pub fn short_entries() -> Vec<&'static str> {
    let mut entries = Vec::with_capacity(FREQ_ENTRIES);
    let mut offset = 0_usize;
    for _ in 0..FREQ_ENTRIES {
        let (candidate, next) = entry(offset);
        entries.push(std::str::from_utf8(candidate).expect("dictionary entries are UTF-8"));
        offset = next;
    }
    entries
}

/// `FREQ_ENTRIES`: how many short keys the table holds.
pub fn short_entry_count() -> usize {
    FREQ_ENTRIES
}

/// `ANCHOR_EVERY`: the stride of the binary search's anchor records.
pub fn anchor_every() -> usize {
    ANCHOR_EVERY
}

/// `FREQ_MAX_CHARS`: the codepoint length cap rule 5 looks up.
pub fn max_key_chars() -> usize {
    FREQ_MAX_CHARS
}

/// Same question for a 2- or 3-codepoint substring, without allocating.
///
/// A window made only of ASCII code points is answered from the short-key
/// lists, which hold exactly the ASCII keys the blob holds; anything else (a
/// non-ASCII code point, which can still be a key, or a length no list covers)
/// takes the UTF-8 encoding and the anchor search.
pub fn contains_chars(chars: &[char]) -> bool {
    if let Some(known) = ascii_key(chars) {
        // Release builds answer from the list only.  Debug builds also run the
        // anchor search and require the same answer, so a stale key list, a
        // length bucket that disagrees with the blob, or an ASCII test that
        // admits a multi-byte code point fails here rather than silently
        // changing the token stream.
        debug_assert_eq!(
            known,
            contains_encoded(chars),
            "the short ASCII key list disagrees for {chars:?}"
        );
        return known;
    }
    contains_encoded(chars)
}

/// The list's answer for an all-ASCII 2- or 3-codepoint window, or `None` when
/// the window has a non-ASCII code point or a length no list covers.
///
/// Rule 3-4 only asks about windows of two or three code points, and an ASCII
/// window of that length is at most three bytes, so comparing the window with
/// the (today four) keys of its bucket is the whole lookup.
#[inline]
fn ascii_key(chars: &[char]) -> Option<bool> {
    let keys: &[&str] = match chars.len() {
        2 => ASCII_FREQ2,
        3 => ASCII_FREQ3,
        _ => return None,
    };
    if chars.iter().any(|character| !character.is_ascii()) {
        return None;
    }
    Some(keys.iter().any(|key| key.chars().eq(chars.iter().copied())))
}

/// Encode the window into a stack buffer and search the blob.
fn contains_encoded(chars: &[char]) -> bool {
    let mut buffer = [0_u8; 16];
    let mut length = 0_usize;
    for character in chars {
        length += character.encode_utf8(&mut buffer[length..]).len();
    }
    contains_bytes(&buffer[..length])
}

/// `FREQ[word] or 1` for the pure-ASCII dictionary entries the Python DAG can
/// match; `None` means "not a dictionary word", which is frequency 1 there.
pub fn ascii_freq(word: &str) -> Option<u32> {
    ASCII_WORDS
        .iter()
        .find(|(candidate, _)| *candidate == word)
        .map(|(_, value)| *value)
}

#[cfg(test)]
mod tests {
    use super::{contains, contains_chars};

    /// Rule 5 asks `FREQ.get(word, 0) > 0` for every 2- and 3-codepoint
    /// substring, so `contains` must agree with the dictionary for *every*
    /// entry the table stores - including the ones that land exactly on an
    /// anchor boundary (`FREQ_ENTRIES / ANCHOR_EVERY` ~ 4 000 of them).
    #[test]
    fn every_stored_short_entry_is_found() {
        let mut missing = Vec::new();
        let mut checked = 0_usize;
        for line in include_str!("../data/dict.txt").lines() {
            let mut fields = line.split_whitespace();
            let (Some(word), Some(frequency)) = (fields.next(), fields.next()) else {
                continue;
            };
            if word.chars().count() > 3 || frequency.parse::<u32>().unwrap_or(0) == 0 {
                continue;
            }
            checked += 1;
            if !contains(word) {
                missing.push(word);
            }
        }
        assert!(checked > 100_000, "only {checked} entries were checked");
        assert!(
            missing.is_empty(),
            "{} entries are missing, e.g. {:?}",
            missing.len(),
            &missing[..missing.len().min(5)]
        );
    }

    /// The short ASCII key lists must hold exactly the ASCII keys the blob
    /// holds, and every ASCII window must answer "this window is one of those
    /// keys" — the whole printable 2-codepoint space (95 × 95) and the whole
    /// 3-codepoint ASCII space (128³ = 2 097 152 windows).  A stale list, a
    /// length bucket that disagrees with the blob, or an ASCII test that
    /// admits a multi-byte code point has nowhere to hide.
    #[test]
    fn the_short_ascii_key_lists_agree_with_the_blob() {
        let mut keys2: Vec<[u8; 2]> = Vec::new();
        let mut keys3: Vec<[u8; 3]> = Vec::new();
        let mut one_byte: Vec<String> = Vec::new();
        for line in include_str!("../data/dict.txt").lines() {
            let mut fields = line.split_whitespace();
            let (Some(word), Some(frequency)) = (fields.next(), fields.next()) else {
                continue;
            };
            if word.chars().count() > 3
                || !word.is_ascii()
                || frequency.parse::<u32>().unwrap_or(0) == 0
            {
                continue;
            }
            match word.as_bytes() {
                [first, second] => keys2.push([*first, *second]),
                [first, second, third] => keys3.push([*first, *second, *third]),
                _ => one_byte.push(word.to_owned()),
            }
        }
        // The generated lists are in `str` order (`build.rs` walks a
        // `BTreeMap`); the dictionary file is not.
        keys2.sort_unstable();
        keys3.sort_unstable();
        // The certified dictionary holds exactly four short ASCII keys:
        // `C#`, `c#`, `C++`, `c++`.  If that set moves, the generated lists move
        // with it and these counts have to be re-derived instead of assumed.
        assert_eq!(
            keys2,
            [*b"C#", *b"c#"],
            "the certified dictionary's 2-codepoint ASCII keys changed"
        );
        assert_eq!(
            keys3,
            [*b"C++", *b"c++"],
            "the certified dictionary's 3-codepoint ASCII keys changed"
        );
        assert!(
            one_byte.is_empty(),
            "single-byte ASCII short keys appeared: {one_byte:?}"
        );

        // Every key answers through both paths, and the generated buckets hold
        // it in exactly one place.
        for &[first, second] in &keys2 {
            let window = [char::from(first), char::from(second)];
            let text: String = window.iter().collect();
            assert!(contains(&text), "{text:?} must be a stored key");
            assert_eq!(
                super::ascii_key(&window),
                Some(true),
                "{text:?} must answer through the 2-codepoint list"
            );
        }
        for &[first, second, third] in &keys3 {
            let window = [char::from(first), char::from(second), char::from(third)];
            let text: String = window.iter().collect();
            assert!(contains(&text), "{text:?} must be a stored key");
            assert_eq!(
                super::ascii_key(&window),
                Some(true),
                "{text:?} must answer through the 3-codepoint list"
            );
        }

        // Exhaustive over both ASCII spaces.  The sweep asks the fast path
        // directly (in a debug build `contains_chars` also runs the anchor
        // search, which would make 2.1 M windows minutes of test time); the
        // dispatch itself is checked on the 2-codepoint space below and by the
        // debug assertion on every tokenized document.
        let mut wrong2: Vec<String> = Vec::new();
        let mut wrong3: Vec<String> = Vec::new();
        for first in 0x20_u8..0x7f {
            for second in 0x20_u8..0x7f {
                let window = [char::from(first), char::from(second)];
                let expected = keys2.binary_search(&[first, second]).is_ok();
                if super::ascii_key(&window) != Some(expected) {
                    wrong2.push(window.iter().collect::<String>());
                }
                assert_eq!(contains_chars(&window), expected, "{window:?}");
            }
        }
        for first in 0_u8..128 {
            for second in 0_u8..128 {
                for third in 0_u8..128 {
                    let window = [char::from(first), char::from(second), char::from(third)];
                    let expected = keys3.binary_search(&[first, second, third]).is_ok();
                    if super::ascii_key(&window) != Some(expected) {
                        wrong3.push(window.iter().collect::<String>());
                    }
                }
            }
        }
        assert!(
            wrong2.is_empty() && wrong3.is_empty(),
            "ASCII windows answered wrongly: 2-codepoint {:?}, 3-codepoint {:?}",
            &wrong2[..wrong2.len().min(5)],
            &wrong3[..wrong3.len().min(5)]
        );

        // A non-ASCII window of either length has no list entry and must ask
        // the blob: `Some(_)` here would answer false for a real key.
        for window in [['語', '料'], ['a', '語']] {
            assert_eq!(super::ascii_key(&window), None, "{window:?}");
        }
        for window in [['語', '料', '庫'], ['a', 'b', '語']] {
            assert_eq!(super::ascii_key(&window), None, "{window:?}");
        }
    }
}
