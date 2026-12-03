//! The `metadata.signature` string (`sag2.py:211-220`, design §3.2).
//!
//! The signature is the first row of the `metadata` table and the only thing
//! that tells a reader whether the database was built for this corpus.  It is
//! `compact_json([fingerprint, chunk_chars, INDEX_SCHEMA, source_dir_or_null,
//! CHUNK_POLICY, *(["plain-text-default"] if not source_dir)])` — byte for byte
//! what [`sag2_json::compact_json`] produces, which is why the type lives here
//! rather than in `sag2-core`.

use std::path::{Path, PathBuf};

use sag2_core::ChunkProfile;
use sag2_json::{compact_json, Value};

/// `sag2.py:34` `INDEX_SCHEMA`.
pub const INDEX_SCHEMA: i64 = 5;

/// `chunking.py:7` `CHUNK_POLICY`.
pub const CHUNK_POLICY: &str = "desktop-sentences-v1";

/// Field names in signature order, used to name a signature mismatch.
const FIELDS: [&str; 6] = [
    "fingerprint",
    "chunk_chars",
    "index_schema",
    "source_dir",
    "chunk_policy",
    "plain_text_default",
];

/// Build the corpus signature for `fingerprint`, `chunk_chars` and `source_dir`.
///
/// `sag2.py:203` stores `source_dir.resolve()` and signs *that*, so a relative
/// `--source-dir` must not produce a foreign signature: the path is made
/// absolute (and symlink-resolved when the directory exists) before it is
/// embedded.  `Path::resolve` in `pathlib` never fails on a missing tail, so
/// the lexical fallback mirrors it.
pub fn signature(fingerprint: &str, chunk_chars: usize, source_dir: Option<&Path>) -> String {
    signature_with(fingerprint, chunk_chars, source_dir, ChunkProfile::DEFAULT)
}

/// [`signature`] for an opt-in [`ChunkProfile`].
///
/// The profile is encoded inside the existing `chunk_policy` field, so the
/// array shape is unchanged and the default profile's bytes are exactly
/// [`signature`]'s.  An index built with another profile therefore differs only
/// in that field and [`changed_field`] names it `"chunk_policy"`.
pub fn signature_with(
    fingerprint: &str,
    chunk_chars: usize,
    source_dir: Option<&Path>,
    chunk_profile: ChunkProfile,
) -> String {
    let mut fields = vec![
        Value::Str(fingerprint.to_owned()),
        Value::Int(chunk_chars as i64),
        Value::Int(INDEX_SCHEMA),
        match source_dir {
            Some(path) => Value::Str(resolve(path).to_string_lossy().into_owned()),
            None => Value::Null,
        },
        Value::Str(chunk_policy(chunk_profile)),
    ];
    if source_dir.is_none() {
        fields.push(Value::Str("plain-text-default".to_owned()));
    }
    compact_json(&Value::Array(fields))
}

/// The `chunk_policy` value for `profile`: the certified name, plus one stable
/// `+<name>` suffix per opt-in bit.
pub fn chunk_policy(profile: ChunkProfile) -> String {
    let mut policy = CHUNK_POLICY.to_owned();
    if profile.contains(ChunkProfile::TABLES) {
        policy.push_str("+tables");
    }
    if profile.contains(ChunkProfile::FORMULAS) {
        policy.push_str("+formulas");
    }
    if profile.contains(ChunkProfile::BOUNDED) {
        policy.push_str("+bounded");
    }
    if profile.contains(ChunkProfile::RESOURCES) {
        policy.push_str("+resources");
    }
    policy
}

/// The opt-in [`ChunkProfile`] a validated signature records, the inverse of
/// [`chunk_policy`].
///
/// Callers that maintain an existing index — `sag2-cli update` — must reproduce
/// the chunk layout its rows were built with.  The signature's `chunk_policy`
/// field is the record: the certified name, optionally followed by `+tables`,
/// `+formulas`, `+bounded` and `+resources` in that order.  `None` when the
/// signature is not the array this build reads, when the base policy is another
/// name, or when a suffix is unknown — a policy this build cannot reproduce must
/// not be approximated by a default.
pub fn chunk_profile_from_signature(stored: &str) -> Option<ChunkProfile> {
    let fields = serde_json::from_str::<Vec<serde_json::Value>>(stored).ok()?;
    let policy = fields.get(4)?.as_str()?;
    let mut rest = policy.strip_prefix(CHUNK_POLICY)?;
    let mut profile = ChunkProfile::DEFAULT;
    while let Some(token) = rest.strip_prefix('+') {
        let (name, tail) = match token.find('+') {
            Some(index) => token.split_at(index),
            None => (token, ""),
        };
        profile = match name {
            "tables" => profile.union(ChunkProfile::TABLES),
            "formulas" => profile.union(ChunkProfile::FORMULAS),
            "bounded" => profile.union(ChunkProfile::BOUNDED),
            "resources" => profile.union(ChunkProfile::RESOURCES),
            _ => return None,
        };
        rest = tail;
    }
    rest.is_empty().then_some(profile)
}

/// `Path.resolve()` (`pathlib`): absolute, symlinks resolved where they exist.
///
/// The contentless read path calls this once at open, so its stored source tree
/// is absolute and independent of a later working-directory change, matching
/// the reference's construction-time `source_dir.resolve()` (`sag2.py:203`).
pub(crate) fn resolve(path: &Path) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }
    if path.is_absolute() {
        return path.to_owned();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path.to_owned(),
    }
}

/// The corpus fingerprint a validated `stored` signature certifies.
///
/// The signature is `compact_json([fingerprint, …])`, so the fingerprint is its
/// first element.  `None` when `stored` is not a JSON array whose first element
/// is a string; [`open`](crate::open) rejects such a signature, so an index
/// that opened always has one.  Callers read the fingerprint through
/// [`CorpusIndex::corpus_fingerprint`](crate::CorpusIndex::corpus_fingerprint)
/// so the layout is parsed in one place.
pub fn fingerprint(stored: &str) -> Option<String> {
    let fields = serde_json::from_str::<Vec<serde_json::Value>>(stored).ok()?;
    fields.first()?.as_str().map(str::to_owned)
}

/// Whether `stored` has the shape [`signature`] produces.
///
/// A signature is a JSON array of `[fingerprint, chunk_chars, index_schema,
/// source_dir|null, chunk_policy]`, plus the `"plain-text-default"` marker when
/// `source_dir` is null (`sag2.py:211-220`).  Only the *shape* is checked: the
/// values are a corpus fingerprint, chunk target and schema revision, so another
/// corpus or an older schema is still a real index.  The ownership check treats
/// this shape as proof of origin only on a file that still has the four core
/// tables; a lone `metadata` table holding an array of the right types is the
/// accidental shape, not an index (the rule lives in `open`'s ownership check).
pub fn has_expected_format(stored: &str) -> bool {
    let Ok(fields) = serde_json::from_str::<Vec<serde_json::Value>>(stored) else {
        return false;
    };
    let text = serde_json::Value::is_string;
    // `Value::Int` is a non-negative integer; `as_u64` also rejects floats.
    let count = |value: &serde_json::Value| value.as_u64().is_some();
    matches!(fields.len(), 5 | 6)
        && text(&fields[0])
        && count(&fields[1])
        && count(&fields[2])
        && (fields[3].is_null() || text(&fields[3]))
        && text(&fields[4])
        && (fields.len() == 5 || text(&fields[5]))
}

/// Name the first signature field that differs between `expected` and `stored`.
///
/// Returns `"signature"` when either side is not a JSON array or when only the
/// length differs, so the caller always has a field name to report.
pub fn changed_field(expected: &str, stored: &str) -> &'static str {
    let (Ok(expected), Ok(stored)) = (
        serde_json::from_str::<Vec<serde_json::Value>>(expected),
        serde_json::from_str::<Vec<serde_json::Value>>(stored),
    ) else {
        return "signature";
    };
    expected
        .iter()
        .zip(stored.iter())
        .position(|(left, right)| left != right)
        .and_then(|index| FIELDS.get(index).copied())
        .unwrap_or("signature")
}

/// The rendered value of one signature field, for a mismatch report.
///
/// `field` is a [`changed_field`] name; the value is the JSON scalar as a
/// string (a string field verbatim, `null` as `null`, an integer in decimal).
/// `None` when `field` names no position or `signature` is not the array
/// [`changed_field`] read, so a caller can already fall back to the whole
/// string it was given.
pub fn field_value(signature: &str, field: &str) -> Option<String> {
    let index = FIELDS.iter().position(|name| *name == field)?;
    let fields = serde_json::from_str::<Vec<serde_json::Value>>(signature).ok()?;
    let value = fields.get(index)?;
    Some(match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    })
}

/// The first **analysis** field (`chunk_chars` onward) two signatures disagree
/// on, when the corpus fingerprint is expected to differ.
///
/// [`changed_field`] names the first difference in order, and the fingerprint
/// is field 0, so an update — which is *supposed* to change the fingerprint —
/// would mask a chunk-target or schema mismatch.  This comparison skips field
/// 0 and reports the same names; a different array length or a value that is
/// not the signature array is `"signature"`.  `None` means the two signatures
/// agree on everything but the fingerprint.
pub fn changed_analysis_field(expected: &str, stored: &str) -> Option<&'static str> {
    let (Ok(expected), Ok(stored)) = (
        serde_json::from_str::<Vec<serde_json::Value>>(expected),
        serde_json::from_str::<Vec<serde_json::Value>>(stored),
    ) else {
        return Some("signature");
    };
    if expected.len() != stored.len() {
        return Some("signature");
    }
    expected
        .iter()
        .zip(stored.iter())
        .enumerate()
        .skip(1)
        .find(|(_, (left, right))| left != right)
        .map(|(index, _)| FIELDS.get(index).copied().unwrap_or("signature"))
}

#[cfg(test)]
mod tests {
    use sag2_core::ChunkProfile;

    use super::{
        changed_field, fingerprint, has_expected_format, signature, signature_with, CHUNK_POLICY,
    };

    #[test]
    fn matches_the_reference_signature_bytes() {
        // The exact string `sag2.py` wrote into golden/indexes/C0.sqlite.
        assert_eq!(
            signature("fixture", 2200, None),
            "[\"fixture\",2200,5,null,\"desktop-sentences-v1\",\"plain-text-default\"]"
        );
        assert!(signature("fix", 10000, None).contains(CHUNK_POLICY));
    }

    #[test]
    fn an_opt_in_chunk_profile_changes_only_the_policy_field() {
        let default = signature("fixture", 2200, None);
        let structured = signature_with("fixture", 2200, None, ChunkProfile::STRUCTURED);
        assert_eq!(
            default,
            "[\"fixture\",2200,5,null,\"desktop-sentences-v1\",\"plain-text-default\"]"
        );
        assert_eq!(
            structured,
            "[\"fixture\",2200,5,null,\"desktop-sentences-v1+tables+formulas\",\"plain-text-default\"]"
        );
        assert_eq!(changed_field(&default, &structured), "chunk_policy");
        assert!(has_expected_format(&structured));
        let bounded = signature_with("fixture", 2200, None, ChunkProfile::BOUNDED);
        assert_eq!(
            bounded,
            "[\"fixture\",2200,5,null,\"desktop-sentences-v1+bounded\",\"plain-text-default\"]"
        );
        let resources = signature_with("fixture", 2200, None, ChunkProfile::RESOURCES);
        assert_eq!(
            resources,
            "[\"fixture\",2200,5,null,\"desktop-sentences-v1+resources\",\"plain-text-default\"]"
        );
    }

    #[test]
    fn source_dir_drops_the_plain_text_marker() {
        let string = signature("fix", 2200, Some(std::path::Path::new("/tmp/corpus")));
        assert_eq!(
            string,
            "[\"fix\",2200,5,\"/tmp/corpus\",\"desktop-sentences-v1\"]"
        );
    }

    #[test]
    fn relative_source_dir_is_signed_as_the_canonical_absolute_path() {
        // F-007: `sag2.py:203` signs `Path.resolve()`, so a relative
        // `--source-dir` must not leak into the signature.  This test signs a
        // *relative* path from two different working directories; with the
        // `resolve()` call removed it fails (`"sub"` instead of the absolute
        // form), so it actually exercises the branch it names.
        let directory = tempfile::tempdir().expect("temp dir");
        let root = std::fs::canonicalize(directory.path()).expect("canonicalize");
        let sub = root.join("sub");
        std::fs::create_dir(&sub).expect("create sub");
        let expected = format!(
            "[\"fix\",2200,5,\"{}\",\"desktop-sentences-v1\"]",
            sub.to_string_lossy()
        );

        let previous = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(&root).expect("enter the temporary root");
        let from_root = signature("fix", 2200, Some(std::path::Path::new("sub")));
        std::env::set_current_dir(&sub).expect("enter the sub directory");
        let from_sub = signature("fix", 2200, Some(std::path::Path::new(".")));
        std::env::set_current_dir(&previous).expect("restore the working directory");

        assert!(from_root.contains(&*sub.to_string_lossy()));
        assert_eq!(from_root, expected);
        // Two working directories, the same real directory, one signature.
        assert_eq!(from_sub, from_root);
    }

    #[test]
    fn names_the_first_differing_field() {
        let left = signature("a", 2200, None);
        assert_eq!(
            changed_field(&left, &signature("b", 2200, None)),
            "fingerprint"
        );
        assert_eq!(
            changed_field(&left, &signature("a", 10000, None)),
            "chunk_chars"
        );
        assert_eq!(
            changed_field(
                &left,
                &signature("a", 2200, Some(std::path::Path::new("/tmp/x")))
            ),
            "source_dir"
        );
        assert_eq!(changed_field(&left, "not-json"), "signature");
    }

    #[test]
    fn the_signature_shape_is_the_shape_this_module_writes() {
        // Every value `signature` can produce passes, whatever the corpus.
        for source_dir in [None, Some(std::path::Path::new("/tmp/corpus"))] {
            let stored = signature("any fingerprint", 2200, source_dir);
            assert!(has_expected_format(&stored), "{stored}");
        }
        // Another corpus, chunk target or schema revision is still an index.
        assert!(has_expected_format(
            "[\"other\",10000,4,null,\"desktop-sentences-v1\",\"plain-text-default\"]"
        ));
    }

    #[test]
    fn the_fingerprint_is_the_first_signature_field() {
        let stored = signature("abc123", 2200, None);
        assert_eq!(fingerprint(&stored).as_deref(), Some("abc123"));
        assert_eq!(
            fingerprint("[\"deadbeef\",2200,5,null,\"p\"]").as_deref(),
            Some("deadbeef")
        );
        for malformed in ["", "not-json", "{}", "[]", "[1,2200,5]"] {
            assert_eq!(fingerprint(malformed), None, "{malformed}");
        }
    }

    #[test]
    fn a_value_that_is_not_a_signature_array_is_not_a_signature() {
        for stored in [
            "",
            "my own signature",
            "notes signature",
            "{}",
            "[]",
            "[\"x\"]",
            "[\"x\",2200,5,null,\"p\",\"plain-text-default\",\"extra\"]",
            // Shape violations, one per position.
            "[1,2200,5,null,\"p\",\"plain-text-default\"]",
            "[\"x\",\"2200\",5,null,\"p\",\"plain-text-default\"]",
            "[\"x\",2200,\"5\",null,\"p\",\"plain-text-default\"]",
            "[\"x\",2200,5,7,\"p\",\"plain-text-default\"]",
            "[\"x\",2200,5,null,7,\"plain-text-default\"]",
            "[\"x\",2200,5,null,\"p\",7]",
            // A negative count is not an integer this module writes.
            "[\"x\",-1,5,null,\"p\",\"plain-text-default\"]",
        ] {
            assert!(!has_expected_format(stored), "{stored}");
        }
    }
}
