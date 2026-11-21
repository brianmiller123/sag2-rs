//! `sag2.py:122` `diversity_tokens` - the term sequence DPP's vectors use.
//!
//! The reference is `re.findall(r"[^\W_]+", text.casefold())`: every maximal
//! run of word characters that is not `_`, after case folding.  CPython's
//! `\w` is `str.isalnum() || '_'`, so `[^\W_]` is exactly `str.isalnum()` -
//! **the interpreter's** Unicode 15.0.0 answer, which is why this module uses
//! [`is_alnum`](crate::is_alnum) and not the `regex`-derived `\p{L}`/`\p{N}`
//! tables (those include code points assigned after 15.0.0).
//!
//! The order is the reference's order (left to right over the folded string),
//! which `rank_dpp` turns into the insertion order of each candidate's term
//! vector (design §9 R5: the compensated `sum()` runs over it).

use crate::{casefold, is_alnum};

/// `Counter(diversity_tokens(content))`'s key stream: folded letter/number
/// runs in left-to-right order (`sag2.py:136-140`).
pub fn diversity_tokens(text: &str) -> Vec<String> {
    let folded = casefold(text);
    let mut tokens = Vec::new();
    let mut current = String::new();
    for character in folded.chars() {
        let scalar = character as u32;
        if is_alnum(scalar) {
            current.push(character);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::diversity_tokens;

    #[test]
    fn are_alnum_runs_after_casefold() {
        assert_eq!(
            diversity_tokens("A.H.G. half-ounce_日本"),
            ["a", "h", "g", "half", "ounce", "日本"]
        );
        assert_eq!(diversity_tokens("  "), Vec::<String>::new());
        assert_eq!(diversity_tokens("ß"), ["ss"]);
    }

    #[test]
    fn follows_cpython_isalnum_not_the_newer_regex_letters() {
        // U+A7DC and U+105C0 were assigned after Unicode 15.0.0: CPython
        // 3.12's `str.isalnum()` (and stdlib `re`'s `\w`) say no, while the
        // `regex` module's `\p{L}` tables say yes.  `diversity_tokens` must
        // follow the interpreter, so these produce no terms.
        assert_eq!(diversity_tokens("\u{a7dc}"), Vec::<String>::new());
        assert_eq!(diversity_tokens("\u{105c0}"), Vec::<String>::new());
        assert_eq!(diversity_tokens("\u{a7dc}a\u{105c0}"), ["a"]);
        // `_` is the one word character `[^\W_]` removes.
        assert_eq!(diversity_tokens("a_1 b"), ["a", "1", "b"]);
    }
}
