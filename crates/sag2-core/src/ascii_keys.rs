// The short ASCII key buckets of the §4.3 FREQ table.
//
// `dict.rs` includes this file with `include!("ascii_keys.rs")` and
// `build.rs` with `include!("src/ascii_keys.rs")`, so "which byte lengths have
// a generated short ASCII key list" has exactly one definition: the library
// answers the question through it (`dict::short_ascii_key`) and the generator
// refuses to emit a pure-ASCII key the table cannot place.
//
// A pure-ASCII word has one byte per code point, so its byte length is its
// code-point length and `FREQ_MAX_CHARS` bounds it.

/// Byte lengths that have a generated short ASCII key list (`ASCII_FREQ2`,
/// `ASCII_FREQ3`), ascending.
pub(crate) const ASCII_KEY_BYTES: [usize; 2] = [2, 3];

/// The list index for a pure-ASCII key of `bytes` bytes, or `None` when no
/// generated list covers that length.
///
/// Read by `build.rs` (which fails the build for `None`) and by the tests that
/// walk the table through both dispatch sites; the tokenizer's hot path indexes
/// [`ASCII_KEY_LISTS`](../../dict/index.html) with a constant instead, so this
/// function has no release caller.
#[allow(dead_code)]
pub(crate) const fn ascii_key_bucket(bytes: usize) -> Option<usize> {
    let mut bucket = 0;
    while bucket < ASCII_KEY_BYTES.len() {
        if ASCII_KEY_BYTES[bucket] == bytes {
            return Some(bucket);
        }
        bucket += 1;
    }
    None
}
