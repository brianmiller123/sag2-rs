//! The §4.3 deterministic FREQ table.
//!
//! `build.rs` extracts the codepoint-length <= 3 dictionary entries into a
//! sorted, NUL-separated blob with one `u32` anchor every 64 entries.  Rule 5
//! of design §4.1 only asks whether a 2- or 3-codepoint substring is in jieba's
//! `FREQ` with a positive frequency, so membership is all this table stores.
//!
//! Lookup is allocation-free: binary search over ~4 000 anchors, then a linear
//! scan of at most 64 NUL-terminated entries.  A window whose code points are
//! all ASCII skips that search: it has a direct index at 7 bits per byte, and
//! `build.rs` derives one bit per ASCII 2- and 3-codepoint key from the same
//! key filter the blob uses, so the bit answers the same question.

include!(concat!(env!("OUT_DIR"), "/dict_consts.rs"));

static FREQ_BLOB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/freq.bin"));
static FREQ_ANCHORS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/freq_anchors.bin"));
/// One bit per ASCII 2-codepoint key, indexed `b0 << 7 | b1`.
static FREQ_ASCII2: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/freq_ascii2.bin"));
/// One bit per ASCII 3-codepoint key, indexed `b0 << 14 | b1 << 7 | b2`.
static FREQ_ASCII3: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/freq_ascii3.bin"));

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
/// A window made only of ASCII code points is answered from the
/// build-generated bitmaps, which hold exactly the ASCII keys the blob holds;
/// anything else (a non-ASCII code point, or a length the bitmaps do not cover)
/// takes the UTF-8 encoding and the anchor search.
pub fn contains_chars(chars: &[char]) -> bool {
    if let Some(known) = ascii_grams(chars) {
        // Release builds answer from the bit only.  Debug builds also run the
        // anchor search and require the same answer, so a shifted index, a
        // dropped key or a bitmap generated from a different key set fails here
        // rather than silently changing the token stream.
        debug_assert_eq!(
            known,
            contains_encoded(chars),
            "the ASCII gram bitmap disagrees for {chars:?}"
        );
        return known;
    }
    contains_encoded(chars)
}

/// The bitmap's answer for an all-ASCII 2- or 3-codepoint window, or `None`
/// when the window has no direct index.
#[inline]
fn ascii_grams(chars: &[char]) -> Option<bool> {
    let first = *chars.first()? as usize;
    let second = *chars.get(1)? as usize;
    if first >= 128 || second >= 128 {
        return None;
    }
    let (bitmap, bit) = match chars.len() {
        2 => (FREQ_ASCII2, first << 7 | second),
        3 => {
            let third = chars[2] as usize;
            if third >= 128 {
                return None;
            }
            (FREQ_ASCII3, first << 14 | second << 7 | third)
        }
        _ => return None,
    };
    Some(bitmap[bit / 8] & (1 << (bit % 8)) != 0)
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

    /// The ASCII bitmaps must answer exactly what the blob answers: every
    /// ASCII key the table stores is a set bit, and every other printable
    /// 2-codepoint ASCII window is a clear one.  A rebuild that wrote the bits
    /// from a different key filter, or an index shift, fails here.
    #[test]
    fn the_ascii_bitmaps_agree_with_the_blob() {
        let mut keys = 0_usize;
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
            let window: Vec<char> = word.chars().collect();
            assert!(contains_chars(&window), "{word:?} is a stored key");
            keys += 1;
        }
        // The certified dictionary holds exactly four ASCII keys: `C#`, `c#`,
        // `C++`, `c++`.  If that set moves, the bitmaps' key filter moves with
        // it and this count has to be re-derived instead of assumed.
        assert_eq!(
            keys, 4,
            "the certified dictionary's ASCII short keys changed"
        );

        let mut rejected = 0_usize;
        for first in 0x20_u8..0x7f {
            for second in 0x20_u8..0x7f {
                let window = [char::from(first), char::from(second)];
                let text: String = window.iter().collect();
                let in_blob = contains(&text);
                assert_eq!(contains_chars(&window), in_blob, "{window:?}");
                if !in_blob {
                    rejected += 1;
                }
            }
        }
        assert_eq!(
            rejected,
            95 * 95 - 2,
            "ASCII 2-codepoint windows off the key set"
        );
    }
}
