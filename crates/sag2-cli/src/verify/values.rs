//! Values as several gates compare and show them: the §1.0 float tolerance and its bit forms,
//! text and span display and exact JSON comparison — and the digest and gunzip that turn golden
//! bytes into values.

use std::collections::BTreeSet;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::report::GateFailures;

/// `eq_f64(a, b) := |a-b| <= 1e-12 * max(1.0, |a|, |b|)` (design §1.0).
const RELATIVE_TOLERANCE: f64 = 1e-12;

pub(super) fn compare_json_exact(
    fixture: &str,
    prefix: &str,
    expected: &serde_json::Value,
    actual: &serde_json::Value,
    gate: &mut GateFailures<'_>,
) {
    if expected == actual {
        return;
    }
    match (expected, actual) {
        (serde_json::Value::Object(expected), serde_json::Value::Object(actual)) => {
            let mut keys: BTreeSet<&str> = expected.keys().map(String::as_str).collect();
            keys.extend(actual.keys().map(String::as_str));
            for key in keys {
                let path = format!("{prefix}.{key}");
                match (expected.get(key), actual.get(key)) {
                    (None, Some(value)) => {
                        gate.push(fixture, path, "<missing>", format!("{value}"))
                    }
                    (Some(value), None) => {
                        gate.push(fixture, path, format!("{value}"), "<missing>")
                    }
                    (Some(left), Some(right)) => {
                        compare_json_exact(fixture, &path, left, right, gate)
                    }
                    (None, None) => {}
                }
            }
        }
        (serde_json::Value::Array(expected), serde_json::Value::Array(actual))
            if expected.len() == actual.len() =>
        {
            for (position, (left, right)) in expected.iter().zip(actual).enumerate() {
                compare_json_exact(fixture, &format!("{prefix}[{position}]"), left, right, gate);
            }
        }
        _ => gate.push(fixture, prefix, format!("{expected}"), format!("{actual}")),
    }
}

pub(super) fn gunzip(path: &Path, compressed: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let mut data = Vec::new();
    flate2::read::GzDecoder::new(compressed)
        .read_to_end(&mut data)
        .map_err(|error| format!("cannot decompress {}: {error}", path.display()))?;
    Ok(data)
}

/// Keep a report readable: full strings can be a whole chunk.
pub(super) fn display_text(text: &str) -> String {
    const LIMIT: usize = 60;
    let mut chars = text.chars();
    let shortened: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_none() {
        format!("{shortened:?}")
    } else {
        format!(
            "{shortened:?}… ({} bytes, sha256 {})",
            text.len(),
            &sha256_hex(text.as_bytes())[..12]
        )
    }
}

/// The compact JSON the reference stores in `chunks.spans`
/// (`sag2.py:302` `compact_json(spans)`).
pub(super) fn serialise_spans(spans: &[(u64, u64)]) -> String {
    let mut text = String::with_capacity(spans.len() * 12 + 2);
    text.push('[');
    for (position, (start, end)) in spans.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        text.push('[');
        text.push_str(&start.to_string());
        text.push(',');
        text.push_str(&end.to_string());
        text.push(']');
    }
    text.push(']');
    text
}

/// `eq_f64` (design §1.0), used only to classify a bit difference as an ulp flip.
pub(super) fn within_tolerance(left: f64, right: f64) -> bool {
    (left - right).abs() <= RELATIVE_TOLERANCE * left.abs().max(1.0).max(right.abs())
}

/// Decode the raw little-endian `struct.pack('<d', score)` hex from the golden.
pub(super) fn bits_to_f64(hex: &str) -> Option<f64> {
    if hex.len() != 16 {
        return None;
    }
    let mut bytes = [0_u8; 8];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(f64::from_le_bytes(bytes))
}

/// `struct.pack('<d', value).hex()`: the golden's score representation.
pub(super) fn hex_bits(value: f64) -> String {
    value
        .to_le_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(bytes);
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_serialise_like_the_reference_compact_json() {
        assert_eq!(serialise_spans(&[(0, 4)]), "[[0,4]]");
        assert_eq!(serialise_spans(&[(0, 4), (6, 9)]), "[[0,4],[6,9]]");
        assert_eq!(serialise_spans(&[]), "[]");
    }

    #[test]
    fn long_content_is_shortened_in_the_report_only() {
        let text = "x".repeat(500);
        let rendered = display_text(&text);
        assert!(rendered.contains("500 bytes"));
        assert!(rendered.len() < text.len());
    }

    // -----------------------------------------------------------------------
    // Seeded divergences in real golden records (audit finding 008).
    //
}
