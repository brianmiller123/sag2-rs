//! Decoding a response body into the [`Response`] `score` reads.

use sag2::{Answer, FatalReason, JudgeError, Object, Response};
use serde_json::{Map, Value};

/// Decodes a response body as `sag2.py:897-906` reads it.
///
/// The body must be UTF-8 JSON: an object with a string `model` and an object
/// `answers`, whose values are objects with a string `type` and a number
/// `noul`.  `usage`, when present, is an object whose `input_tokens` and
/// `output_tokens`, when present, are non-negative integers; each is 0 when
/// absent.  Anything else is [`FatalReason::UndecodableBody`], the reference's
/// uncaught error from `response.json()` or `score`.  Stricter than the
/// reference for the two counts: where `sag2.py:904-905` carries whatever the
/// endpoint wrote under `input_tokens` or `output_tokens` into its usage, a
/// count here that is not a non-negative integer is `UndecodableBody` as well.
///
/// `answers` is in the parsed body's key order; no consumer depends on the
/// order.  The accounting is left to the caller: `request_attempts` is the 1
/// the reference writes, and `http_attempts` and `failed_attempts` are unset.
pub(crate) fn decode_response(body: &[u8]) -> Result<Response, JudgeError> {
    let text = std::str::from_utf8(body).map_err(|_| undecodable())?;
    match serde_json::from_str(text).map_err(|_| undecodable())? {
        Value::Object(object) => decode_object(&object),
        _ => Err(undecodable()),
    }
}

/// Decodes the object of a response body — read as UTF-8 JSON text by
/// [`decode_response`], or a journal's stored `response` — the same way.
pub(crate) fn decode_object(object: &Map<String, Value>) -> Result<Response, JudgeError> {
    let answers = field(object, "answers")?
        .as_object()
        .ok_or_else(undecodable)?
        .iter()
        .map(|(key, value)| {
            let answer = value.as_object().ok_or_else(undecodable)?;
            Ok((
                key.clone(),
                Answer {
                    question_type: field(answer, "type")?
                        .as_str()
                        .ok_or_else(undecodable)?
                        .to_owned(),
                    noul: field(answer, "noul")?.as_f64().ok_or_else(undecodable)?,
                },
            ))
        })
        .collect::<Result<Vec<_>, JudgeError>>()?;
    let (input_tokens, output_tokens) = match object.get("usage") {
        None => (0, 0),
        Some(Value::Object(usage)) => (
            tokens(usage, "input_tokens")?,
            tokens(usage, "output_tokens")?,
        ),
        Some(_) => return Err(undecodable()),
    };
    Ok(Response {
        model: field(object, "model")?
            .as_str()
            .ok_or_else(undecodable)?
            .to_owned(),
        answers,
        input_tokens,
        output_tokens,
        request_attempts: 1,
        http_attempts: None,
        failed_attempts: Object::new(),
    })
}

fn undecodable() -> JudgeError {
    JudgeError::Fatal {
        reason: FatalReason::UndecodableBody,
    }
}

/// The value under `key`; a missing one makes the body undecodable.
fn field<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a Value, JudgeError> {
    object.get(key).ok_or_else(undecodable)
}

fn tokens(usage: &Map<String, Value>, key: &str) -> Result<usize, JudgeError> {
    match usage.get(key) {
        None => Ok(0),
        Some(value) => value
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .ok_or_else(undecodable),
    }
}

#[cfg(test)]
mod tests {
    use super::decode_response;

    #[test]
    fn the_body_is_read_as_score_reads_it() {
        let bare = br#"{"model":"jev-1","answers":{}}"#;
        let response = decode_response(bare).expect("usage is optional");
        assert_eq!((response.input_tokens, response.output_tokens), (0, 0));
        assert!(response.answers.is_empty());
        assert_eq!(response.request_attempts, 1);
        assert_eq!(response.http_attempts, None);
        assert!(response.failed_attempts.is_empty());

        let with_usage = br#"{"model":"jev-1","answers":{"candidate_7":{"type":"noul","noul":0}},"usage":{"input_tokens":3}}"#;
        let response = decode_response(with_usage).expect("a partial usage");
        assert_eq!((response.input_tokens, response.output_tokens), (3, 0));
        assert_eq!(response.answers[0].1.noul, 0.0);

        for body in [
            &br#"{"model":"jev-1","answers":{},"usage":null}"#[..],
            br#"{"model":"jev-1","answers":{},"usage":{"input_tokens":-1}}"#.as_slice(),
            br#"{"model":7,"answers":{}}"#.as_slice(),
            br#"{"model":"jev-1","answers":{"candidate_7":{"type":"noul","noul":"0.5"}}}"#
                .as_slice(),
        ] {
            assert!(
                decode_response(body).is_err(),
                "{} is not a judge response",
                String::from_utf8_lossy(body)
            );
        }
    }
}
