//! The `search-dump --context <file.json>` input (`plans/context-parity.md` §3).
//!
//! `agentic_sag2.py:73-85` hands `search_sag2` a dict with four keys; this
//! module reads the same shape from a file and turns it into
//! [`SearchContext`].  The reference's dict semantics are load-bearing, so the
//! reader is deliberately not `serde_json`:
//!
//! * **Key order is preserved.**  `previous_decisions` and `search_history`
//!   are carried into the judge state verbatim (`sag2.py:834-836`), so the
//!   compact JSON the state carries has the file's key order.  `serde_json`'s
//!   default `Map` is a `BTreeMap` and would reorder them.
//! * **A duplicate key keeps its first position and the last value**, exactly
//!   like a Python `dict` built by `json.loads` (and [`Object::insert`]).
//! * **Ints stay ints.**  A `top20_ids` entry must be a JSON integer, and the
//!   port's `Value::Int` carries it without passing through `f64`.
//!
//! **The rejected alternative is `serde_json` with `preserve_order`.**  That
//! feature gives `Map` the required `IndexMap` semantics (and `Number` keeps
//! the int/float split), and both `serde_json` and `indexmap` are in the
//! workspace's lock file and vendor tree, so availability is not the reason it
//! is not adopted.  It is rejected for its blast radius: Cargo features unify
//! per crate graph, so enabling `preserve_order` on a `sag2-bench` dependency
//! changes the concrete type of every `serde_json::Map` in `sag2-cli` and
//! `sag2` as well — the `verify` report serialisation
//! (`crates/sag2-cli/src/verify.rs`), currently `BTreeMap`-ordered and
//! byte-stable, would switch to insertion order.  (`sag2-index` compiles
//! against the changed `Map` type too, but only reads it: its statistics and
//! metadata bytes come from explicit `BTreeMap` order.)  Re-baselining those
//! bytes is not a bench-only change, and this
//! reader would still have to own the typed-key validation, the pre-index
//! failure ordering, the `i64` bound and the depth bound.  The semantics this
//! module needs are pinned by `objects_keep_insertion_order_and_duplicate_positions`
//! (first position, last value) and the usage-error tests, so the 200-line
//! reader is the smaller liability.
//!
//! The four top-level keys are type-checked strictly (plans/context-parity.md
//! §3): `original_question` is a string, `evidence` an array of objects,
//! `search_history` an array of objects whose `call` is an integer and whose
//! `top20_ids` is an integer array, and `previous_decisions` an array.  Any
//! violation is a usage error (exit 2) raised before the index is opened; extra
//! top-level keys — the real caller also sends `confirmed_relations` and
//! `unresolved_relations` (`agentic_sag2.py:83`) — are ignored.
//!
//! Two input limits are the port's own, and both are usage errors:
//!
//! * **JSON integers are `i64`.**  `Value::Int` is 64-bit, so
//!   `9223372036854775808` is refused with `integer <value> does not fit in 64
//!   bits` while CPython's arbitrary-precision `int` would carry it into the
//!   state.  Chunk ids, `call` counters and `top20_ids` are 64-bit ids, so the
//!   narrowing is unreachable from `agentic_sag2.py`; the divergence is
//!   documented in `tools/differential/README.md`.
//! * **Nesting is at most [`MAX_DEPTH`] levels.**  The reader is recursive, so
//!   the bound turns a stack overflow into the same usage error as any other
//!   malformed context.
//!
//! An `evidence` entry only has to provide what the judge state reads for a
//! context entry: `id`, `title`, `content`, and `heading` when present
//! (`sag2.py:836-843`).  The remaining keys of a returned candidate
//! (`document_id`, `previous_jev_score`, …) are read when present so the object
//! is reconstructed faithfully, and ignored otherwise.

use std::fs;
use std::path::Path;

use sag2::{Candidate, Hit, SearchContext, Value};

/// Read and validate a context file into the search loop's context.
pub(crate) fn load(path: &Path) -> Result<SearchContext, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("cannot read context file {}: {error}", path.display()))?;
    let value = parse(&text)
        .map_err(|error| format!("context file {} is not valid JSON: {error}", path.display()))?;
    context_from_value(&value).map_err(|error| format!("context file {}: {error}", path.display()))
}

/// Validate a parsed context document and build the search-loop context.
fn context_from_value(value: &Value) -> Result<SearchContext, String> {
    let Value::Object(object) = value else {
        return Err("the top level is not a JSON object".to_owned());
    };
    let original_question = match object.get("original_question") {
        Some(Value::Str(text)) => text.clone(),
        Some(_) => return Err("`original_question` is not a string".to_owned()),
        None => return Err("`original_question` is missing".to_owned()),
    };
    let evidence = match object.get("evidence") {
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(position, item)| evidence_candidate(position, item))
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err("`evidence` is not an array".to_owned()),
        None => return Err("`evidence` is missing".to_owned()),
    };
    let search_history = match object.get("search_history") {
        Some(Value::Array(items)) => {
            for (position, item) in items.iter().enumerate() {
                check_history_entry(position, item)?;
            }
            items.clone()
        }
        Some(_) => return Err("`search_history` is not an array".to_owned()),
        None => return Err("`search_history` is missing".to_owned()),
    };
    let previous_decisions = match object.get("previous_decisions") {
        Some(Value::Array(_)) => object
            .get("previous_decisions")
            .expect("the key was just matched")
            .clone(),
        Some(_) => return Err("`previous_decisions` is not an array".to_owned()),
        None => return Err("`previous_decisions` is missing".to_owned()),
    };
    Ok(SearchContext {
        original_question,
        evidence,
        search_history,
        previous_decisions,
    })
}

/// One `context["evidence"]` entry as a [`Candidate`].
///
/// The judge state reads `id`, `title`, `content` and `heading`
/// (`sag2.py:836-843`); the rest of a returned candidate is optional here.
fn evidence_candidate(position: usize, value: &Value) -> Result<Candidate, String> {
    let Value::Object(object) = value else {
        return Err(format!("`evidence[{position}]` is not an object"));
    };
    let id = match object.get("id") {
        Some(Value::Int(id)) => *id,
        Some(_) => return Err(format!("`evidence[{position}].id` is not an integer")),
        None => return Err(format!("`evidence[{position}].id` is missing")),
    };
    let title = match object.get("title") {
        Some(Value::Str(title)) => title.clone(),
        Some(_) => return Err(format!("`evidence[{position}].title` is not a string")),
        None => return Err(format!("`evidence[{position}].title` is missing")),
    };
    let content = match object.get("content") {
        Some(Value::Str(content)) => content.clone(),
        Some(_) => return Err(format!("`evidence[{position}].content` is not a string")),
        None => return Err(format!("`evidence[{position}].content` is missing")),
    };
    let heading = match object.get("heading") {
        Some(Value::Str(heading)) => heading.clone(),
        Some(Value::Null) | None => String::new(),
        Some(_) => return Err(format!("`evidence[{position}].heading` is not a string")),
    };
    let document_id = match object.get("document_id") {
        Some(Value::Int(document_id)) => *document_id,
        Some(_) => {
            return Err(format!(
                "`evidence[{position}].document_id` is not an integer"
            ))
        }
        None => 0,
    };
    let previous_jev_score = match object.get("previous_jev_score") {
        Some(Value::Float(score)) => Some(*score),
        Some(Value::Int(score)) => Some(*score as f64),
        Some(Value::Null) | None => None,
        Some(_) => {
            return Err(format!(
                "`evidence[{position}].previous_jev_score` is not a number"
            ))
        }
    };
    Ok(Candidate {
        hit: Hit {
            id,
            document_id,
            title,
            heading,
            content,
            full_doc: None,
            spans: Vec::new(),
            characters: 0,
            source_id: String::new(),
            // The state builder never reads a context entry's score; the
            // BM25 score of the turn that produced the object is not in the
            // context file's contract.
            score: 0.0,
        },
        hop: 0,
        fusion_score: 0.0,
        jev_score: 0.0,
        jev_model: None,
        previous_jev_score,
    })
}

/// `search_history` entries are carried verbatim, but `agentic_sag2.py:74`
/// builds `{"call": n, "query": …, "top20_ids": [...]}`; both typed fields must
/// be the documented kind.
fn check_history_entry(position: usize, value: &Value) -> Result<(), String> {
    let Value::Object(object) = value else {
        return Err(format!("`search_history[{position}]` is not an object"));
    };
    match object.get("call") {
        Some(Value::Int(_)) => {}
        Some(_) => {
            return Err(format!(
                "`search_history[{position}].call` is not an integer"
            ))
        }
        None => return Err(format!("`search_history[{position}].call` is missing")),
    }
    match object.get("top20_ids") {
        Some(Value::Array(ids)) => {
            if ids.iter().any(|id| !matches!(id, Value::Int(_))) {
                return Err(format!(
                    "`search_history[{position}].top20_ids` holds a non-integer"
                ));
            }
        }
        Some(_) => {
            return Err(format!(
                "`search_history[{position}].top20_ids` is not an array"
            ))
        }
        None => return Err(format!("`search_history[{position}].top20_ids` is missing")),
    }
    Ok(())
}

// --------------------------------------------------------------------------
// A JSON reader that preserves object key order and JSON integer types.

/// The deepest nesting a context document may use.
///
/// The reader is recursive (one frame per `[`/`{`), so a syntactically valid
/// file of arbitrary depth would exhaust the stack instead of producing a
/// usage error.  Real contexts are depth 3-6 (`agentic_sag2.py:73-85`), and
/// extra top-level keys must be accepted-and-ignored, so the bound is generous
/// but finite: deeper input is refused with the same usage error as any other
/// malformed file.
const MAX_DEPTH: usize = 128;

/// Parse one JSON document, rejecting trailing content.
pub(crate) fn parse(text: &str) -> Result<Value, String> {
    let mut parser = Parser {
        bytes: text.as_bytes(),
        position: 0,
        depth: 0,
    };
    parser.skip_whitespace();
    let value = parser.value()?;
    parser.skip_whitespace();
    if parser.position != parser.bytes.len() {
        return Err(parser.error("trailing characters after the document"));
    }
    Ok(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    position: usize,
    depth: usize,
}

impl Parser<'_> {
    fn error(&self, message: &str) -> String {
        format!("{message} at byte {}", self.position)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.position).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.position += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        match self.peek() {
            Some(actual) if actual == byte => {
                self.position += 1;
                Ok(())
            }
            _ => Err(self.error(&format!("expected {:?}", char::from(byte)))),
        }
    }

    fn literal(&mut self, text: &str, value: Value) -> Result<Value, String> {
        if self.bytes[self.position..].starts_with(text.as_bytes()) {
            self.position += text.len();
            Ok(value)
        } else {
            Err(self.error("invalid literal"))
        }
    }

    fn value(&mut self) -> Result<Value, String> {
        if self.depth == MAX_DEPTH {
            return Err(self.error(&format!("nesting deeper than {MAX_DEPTH} levels")));
        }
        self.depth += 1;
        let value = self.value_inner();
        self.depth -= 1;
        value
    }

    fn value_inner(&mut self) -> Result<Value, String> {
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Value::Str(self.string()?)),
            Some(b't') => self.literal("true", Value::Bool(true)),
            Some(b'f') => self.literal("false", Value::Bool(false)),
            Some(b'n') => self.literal("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(self.error("expected a JSON value")),
            None => Err(self.error("unexpected end of input")),
        }
    }

    fn object(&mut self) -> Result<Value, String> {
        self.expect(b'{')?;
        let mut object = sag2::Object::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.position += 1;
            return Ok(Value::Object(object));
        }
        loop {
            self.skip_whitespace();
            if self.peek() != Some(b'"') {
                return Err(self.error("expected an object key"));
            }
            let key = self.string()?;
            self.skip_whitespace();
            self.expect(b':')?;
            self.skip_whitespace();
            let value = self.value()?;
            // A Python `dict` keeps the first position and the last value.
            object.insert(key, value);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b'}') => {
                    self.position += 1;
                    return Ok(Value::Object(object));
                }
                _ => return Err(self.error("expected `,` or `}`")),
            }
        }
    }

    fn array(&mut self) -> Result<Value, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.position += 1;
            return Ok(Value::Array(items));
        }
        loop {
            self.skip_whitespace();
            items.push(self.value()?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => self.position += 1,
                Some(b']') => {
                    self.position += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.error("expected `,` or `]`")),
            }
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            match self.peek() {
                None => return Err(self.error("unterminated string")),
                Some(b'"') => {
                    self.position += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.position += 1;
                    self.escape(&mut out)?;
                }
                Some(byte) if byte < 0x20 => {
                    return Err(self.error("unescaped control character in a string"))
                }
                Some(_) => {
                    let start = self.position;
                    while let Some(byte) = self.peek() {
                        if byte == b'"' || byte == b'\\' || byte < 0x20 {
                            break;
                        }
                        self.position += 1;
                    }
                    // The input is `&str`, so a byte-run boundary is a char
                    // boundary: `from_utf8` cannot fail here.
                    out.push_str(
                        std::str::from_utf8(&self.bytes[start..self.position])
                            .expect("the input is UTF-8"),
                    );
                }
            }
        }
    }

    fn escape(&mut self, out: &mut String) -> Result<(), String> {
        match self.peek() {
            Some(b'"') => {
                out.push('"');
                self.position += 1;
            }
            Some(b'\\') => {
                out.push('\\');
                self.position += 1;
            }
            Some(b'/') => {
                out.push('/');
                self.position += 1;
            }
            Some(b'b') => {
                out.push('\u{8}');
                self.position += 1;
            }
            Some(b'f') => {
                out.push('\u{c}');
                self.position += 1;
            }
            Some(b'n') => {
                out.push('\n');
                self.position += 1;
            }
            Some(b'r') => {
                out.push('\r');
                self.position += 1;
            }
            Some(b't') => {
                out.push('\t');
                self.position += 1;
            }
            Some(b'u') => {
                self.position += 1;
                let first = self.hex4()?;
                if (0xD800..0xDC00).contains(&first) {
                    // A high surrogate must be followed by a low surrogate.
                    self.expect(b'\\')?;
                    self.expect(b'u')?;
                    let second = self.hex4()?;
                    if !(0xDC00..0xE000).contains(&second) {
                        return Err(self.error("unpaired high surrogate"));
                    }
                    let character = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                    out.push(
                        char::from_u32(character)
                            .ok_or_else(|| self.error("invalid surrogate pair"))?,
                    );
                } else if (0xDC00..0xE000).contains(&first) {
                    return Err(self.error("unpaired low surrogate"));
                } else {
                    out.push(
                        char::from_u32(first)
                            .ok_or_else(|| self.error("invalid unicode escape"))?,
                    );
                }
            }
            _ => return Err(self.error("invalid string escape")),
        }
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let mut value = 0u32;
        for _ in 0..4 {
            let byte = self.peek().ok_or_else(|| self.error("truncated escape"))?;
            let digit = (byte as char)
                .to_digit(16)
                .ok_or_else(|| self.error("invalid hexadecimal digit"))?;
            value = value * 16 + digit;
            self.position += 1;
        }
        Ok(value)
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.position;
        if self.peek() == Some(b'-') {
            self.position += 1;
        }
        match self.peek() {
            Some(b'0') => self.position += 1,
            Some(b'1'..=b'9') => {
                self.position += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.position += 1;
                }
            }
            _ => return Err(self.error("invalid number")),
        }
        let mut integral = true;
        if self.peek() == Some(b'.') {
            integral = false;
            self.position += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("invalid fraction"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            integral = false;
            self.position += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.position += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(self.error("invalid exponent"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.position += 1;
            }
        }
        let text =
            std::str::from_utf8(&self.bytes[start..self.position]).expect("the input is UTF-8");
        if integral {
            text.parse::<i64>()
                .map(Value::Int)
                .map_err(|_| self.error(&format!("integer {text} does not fit in 64 bits")))
        } else {
            text.parse::<f64>()
                .map(Value::Float)
                .map_err(|_| self.error("invalid float"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{context_from_value, parse, MAX_DEPTH};
    use sag2::Value;

    #[test]
    fn objects_keep_insertion_order_and_duplicate_positions() {
        let value = parse(r#"{"b":1,"a":2,"b":3}"#).expect("valid JSON");
        let Value::Object(object) = &value else {
            panic!("expected an object");
        };
        let keys: Vec<&str> = object.iter().map(|(key, _)| key).collect();
        assert_eq!(keys, ["b", "a"]);
        assert_eq!(object.get("b"), Some(&Value::Int(3)));
        assert_eq!(sag2_json::compact_json(&value), r#"{"b":3,"a":2}"#);
    }

    #[test]
    fn numbers_keep_integer_types() {
        assert_eq!(parse("-0").expect("int"), Value::Int(0));
        assert_eq!(parse("12").expect("int"), Value::Int(12));
        assert_eq!(parse("1.0").expect("float"), Value::Float(1.0));
        assert_eq!(parse("1e3").expect("float"), Value::Float(1000.0));
        assert!(parse("9007199254740993").is_ok());
        assert_eq!(
            parse("-9223372036854775808").expect("i64::MIN"),
            Value::Int(i64::MIN)
        );
        // The port's `Value::Int` is 64-bit; CPython's int is not.  The error
        // names the offending value so a diverging input is diagnosable.
        let error = parse("9223372036854775808").expect_err("over i64::MAX");
        assert!(
            error.contains("integer 9223372036854775808 does not fit in 64 bits"),
            "{error}"
        );
        let error = parse("-9223372036854775809").expect_err("under i64::MIN");
        assert!(
            error.contains("integer -9223372036854775809 does not fit in 64 bits"),
            "{error}"
        );
    }

    #[test]
    fn deep_nesting_is_a_usage_error_not_a_stack_overflow() {
        let accepted = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(parse(&accepted).is_ok());
        let refused = format!("{}{}", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        let error = parse(&refused).expect_err("deeper than the bound");
        assert!(
            error.contains(&format!("nesting deeper than {MAX_DEPTH} levels")),
            "{error}"
        );
        // Nesting inside an *ignored* extra key is refused too: the reader
        // cannot know which keys are ignored until the document is parsed.
        let document = format!(
            r#"{{"original_question":"q","evidence":[],"search_history":[],"previous_decisions":[],"extra":{}"#,
            "[".repeat(MAX_DEPTH + 1)
        );
        let error = parse(&document).expect_err("deep ignored key");
        assert!(
            error.contains(&format!("nesting deeper than {MAX_DEPTH} levels")),
            "{error}"
        );
    }

    #[test]
    fn strings_decode_escapes_and_surrogate_pairs() {
        assert_eq!(
            parse(r#""a\t\"\\\u4e2d\ud83d\ude00""#).expect("string"),
            Value::Str("a\t\"\\中😀".to_owned())
        );
        assert!(parse("\"\u{1}\"").is_err());
        assert!(parse(r#""\ud800""#).is_err());
    }

    #[test]
    fn malformed_documents_are_rejected() {
        for text in ["{", "[1,]", "{,}", "01", "nul", "\"x\" 1"] {
            assert!(parse(text).is_err(), "accepted {text:?}");
        }
    }

    #[test]
    fn context_requires_the_four_typed_keys() {
        let good = parse(
            r#"{"original_question":"q","evidence":[{"id":1,"title":"t","content":"c"}],
                "search_history":[{"call":1,"query":"q","top20_ids":[1,2]}],
                "previous_decisions":[],"confirmed_relations":[]}"#,
        )
        .expect("JSON");
        let context = context_from_value(&good).expect("valid context");
        assert_eq!(context.original_question, "q");
        assert_eq!(context.evidence.len(), 1);
        assert_eq!(context.evidence[0].hit.id, 1);

        for bad in [
            r#"{"evidence":[],"search_history":[],"previous_decisions":[]}"#,
            r#"{"original_question":1,"evidence":[],"search_history":[],"previous_decisions":[]}"#,
            r#"{"original_question":"q","evidence":{},"search_history":[],"previous_decisions":[]}"#,
            r#"{"original_question":"q","evidence":[],"search_history":{},"previous_decisions":[]}"#,
            r#"{"original_question":"q","evidence":[],"search_history":[{"call":"1","top20_ids":[]}],"previous_decisions":[]}"#,
            r#"{"original_question":"q","evidence":[],"search_history":[{"call":1,"top20_ids":["x"]}],"previous_decisions":[]}"#,
            r#"{"original_question":"q","evidence":[],"search_history":[],"previous_decisions":{}}"#,
            r#"{"original_question":"q","evidence":[{"title":"t","content":"c"}],"search_history":[],"previous_decisions":[]}"#,
        ] {
            assert!(
                context_from_value(&parse(bad).expect("JSON")).is_err(),
                "accepted {bad}"
            );
        }
    }
}
