//! The request journal of the reference (`model_api.py:39-134`): what every
//! attempt and every successful response looked like, kept under the digest
//! of the request, and replayed from there.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use sag2::{
    Canceller, FatalReason, JudgeError, Object, Payload, Response, Transport, TransportKind, Value,
};
use serde_json::{Map, Value as Json};
use sha2::{Digest, Sha256};

use crate::decode::decode_object;
use crate::transport::{normalize_endpoint, AttemptRecord, HttpTransport};

/// The service the journal keeps, as `RecordedJev` names it (`model_api.py:134`).
const SERVICE: &str = "jev";

/// What replaces the API key in a decoded response.
const REDACTED: &str = "<REDACTED>";

/// A [`Transport`] that answers from a journal and never sends anything: the
/// replay half of the reference's `RequestJournal.post` (`model_api.py:50-57`).
///
/// A request is looked up under the digest of its endpoint and payload
/// ([`RequestJournal`] says what the key is).  A record with a `response` is
/// decoded as a live 2xx body is, with `request_attempts` 1, `http_attempts`
/// set only when the stored response has the key and `failed_attempts` empty
/// unless it has that too (`sag2.py:901-903`).  A record without a
/// response object, or one that cannot be read or parsed, is
/// [`JudgeError::Fatal`] with [`FatalReason::Journal`], which names the
/// record's path: the saved response must be inspected before the request
/// is made again (`model_api.py:52-56`).  A stored response that is not a
/// judge response is [`FatalReason::UndecodableBody`]; its path is in the
/// crate's error log.  A record whose `response` does not equal the parse of
/// its `raw_response` is [`FatalReason::Journal`] naming the record: the two
/// fields must corroborate each other, or the record may be corrupted.  No
/// record is [`JudgeError::DataGap`] with the digest: a score is never
/// invented.
///
/// The committed `golden/journal` Gate C replays is oracle-derived, not a
/// provider's: `tools/export_golden.py` generates it for the payloads Gate C
/// recorded and answers them with the reference tests' `OracleJev` (design
/// §7.2, decision record of 2026-11-24).  The key and the miss
/// ([`JudgeError::DataGap`]) are the reference's.
///
/// `requests` counts the calls and `hits` those a record answered; the
/// difference counts the data gaps and the calls that ended in
/// [`JudgeError::Fatal`] alike.
#[derive(Debug)]
pub struct ReplayTransport {
    directory: PathBuf,
    endpoint: String,
    requests: AtomicUsize,
    hits: AtomicUsize,
}

impl ReplayTransport {
    /// Answers from `directory/jev`, under the key of the endpoint
    /// `HttpTransport` would post to: `endpoint` is normalised as the
    /// reference's `RecordedJev` normalises it (`sag2.py:768`, `:772-773`).
    pub fn new(directory: &Path, endpoint: &str) -> Self {
        Self {
            directory: directory.join(SERVICE),
            endpoint: normalize_endpoint(endpoint),
            requests: AtomicUsize::new(0),
            hits: AtomicUsize::new(0),
        }
    }

    /// How many requests were made.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }

    /// How many of them a record answered.
    pub fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }
}

impl Transport for ReplayTransport {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        let key = Key::of(&self.directory, &self.endpoint, payload);
        match key.read()? {
            Some((response, _)) => {
                self.hits.fetch_add(1, Ordering::Relaxed);
                Ok(response)
            }
            None => Err(JudgeError::DataGap { digest: key.digest }),
        }
    }
}

/// The replay and the record half of the reference's `RequestJournal.post`
/// for the service `"jev"` (`model_api.py:47-111`): a [`Transport`] that
/// answers from the journal and, when it has nothing, sends the request
/// through its [`HttpTransport`], keeping what every attempt and the success
/// looked like.
///
/// **Files.** All under `directory/jev/`, UTF-8 JSON with two-space
/// indentation and a final newline, each written to `<name>.tmp` beside its
/// target and renamed into place (`write_json`, `model_api.py:15-20`):
///
/// - `<digest>.attempt-<nnnn>.json` for every attempt that ended with a body
///   that is UTF-8, numbered from one plus the attempt files already
///   present, in the reference's key order `status`, `error`, `seconds`,
///   `body`.  `body` is the response
///   text with every occurrence of the API key replaced by `<REDACTED>`, or
///   `null` when a transport failure ended the attempt; `error` is
///   `TimeoutError` or `ClientConnectionError`, the two classes the
///   reference catches (`model_api.py:71`), not the concrete subclass it
///   would name.
/// - `<digest>.json` once a 200 arrived: `endpoint`, `request`,
///   `raw_response`, then `response` once the body proved to be a JSON
///   object whose `error` is absent or false as Python reads it — `null`,
///   `false`, `0`, `0.0`, `""`, `{}`, `[]` and the like (`model_api.py:82-91`).
///
/// **The key.** `sha256(compact_json([endpoint, payload]))` in lowercase
/// hex (`model_api.py:48`), over the endpoint the transport posts to and
/// the payload as [`Payload::to_value`] builds it.
///
/// **What is identical to the reference and what is not.**  The files, their
/// names, the top-level key order (and the payload's order inside `request`),
/// the field types and the indentation are.  The textual form of floats is
/// not (`1.5e-5` for Python's `1.5e-05`), nor is the key order inside
/// `response`: sorted here, the provider's there.  Both sides only ever parse
/// these files, so a journal the reference wrote replays here and one written
/// here is read by the reference.
///
/// **Never the key on disk.**  Neither file holds the API key: the body is
/// redacted before it is kept, and the decoded `response`'s strings are
/// redacted as well, so an escaped echo (`\u0074…`) the byte-level pass cannot
/// see does not survive in the parsed object.  Headers are never written.
///
/// **Who decides what.**  The retry loop is the transport's
/// ([`HttpTransport::request_observed`]); the journal writes and accounts
/// and retries nothing on its own.  It ends a request by itself only as the
/// reference's `post` does once an attempt is over: a 200 whose body is no
/// JSON object or whose `error` is true as Python reads it leaves its record
/// without `response` and is [`JudgeError::Fatal`] (`model_api.py:86-89`),
/// and a 2xx other than 200 is no success (`model_api.py:82`, `:93-97`): it
/// `Fatal { Status }`.  A directory that cannot be made or a file that cannot
/// be written ends the request at once with [`FatalReason::Journal`] naming
/// the error and the path, as the reference's uncaught `OSError` does
/// (`model_api.py:73-91`): no further request is sent and no delay follows.
/// Every other failure is the loop's error, passed on unchanged; the attempt
/// directory, which the reference's error names (`model_api.py:94-97`), is in
/// the crate's error log.  An attempt the cancel channel cuts short ends no
/// attempt file and no journal record.
///
/// **Where the port does not do what the reference does.**  Where the
/// reference's `post` dies on an uncaught exception, the port ends the
/// request with an error instead: [`FatalReason::Journal`] names the record
/// that must be inspected or cannot be read, and the file that could not be
/// written.  Three outcomes differ further:
///
/// - A body that is not UTF-8.  The reference's `response.text()`
///   (`model_api.py:70`) raises `UnicodeDecodeError` before the status is
///   examined, and the exception leaves `post` before anything is written.
///   The port writes no attempt file and no record for that attempt and
///   updates no progress, whatever the status, and logs no line for it; the
///   transport's own classification decides what follows — a 2xx ends the
///   request with `Fatal { UndecodableBody }`, a status the loop retries is
///   retried, which is further than the reference gets.  This is the one
///   place where the port does not copy the reference's crash into an error
///   of its own.
/// - A response whose body did not arrive intact: cut off, or not before the
///   attempt's timeout.  The reference has two sub-cases.  A body that ends
///   early raises `ClientPayloadError`, which its `except` (`model_api.py:71`)
///   does not catch: `post` dies before `write_json` (`:73`), nothing is
///   written and the next run sends the request again.  A connection reset or
///   a timeout while reading the body is caught — the same `except` lists
///   `TimeoutError`: it writes `"status": 200` with the error class
///   (`TimeoutError` for a timeout) and `"body": null`, then, because the
///   status is 200, a record without `response`, and dies on
///   `json.loads(None)` (`:82-85`) with a `TypeError`.  The port has one rule
///   for all three: the attempt file only, with the status it kept and
///   `"body": null`; no record, so the next request for that digest is sent
///   again.  The loop's own rule decides what follows the attempt: a body cut
///   off ends the request with `Transport { Connection }`, a body that timed
///   out is retried.  An attempt file where the reference's uncaught
///   sub-case writes none is a divergence of the port.
/// - A 2xx other than 200 whose body does not decode as a judge response
///   ends as the loop's `Fatal { UndecodableBody }`; only a decodable one
///   ends as `Fatal { Status }`, the reference's `RuntimeError`.
#[derive(Debug)]
pub struct RequestJournal {
    directory: PathBuf,
    transport: HttpTransport,
    records: Mutex<Vec<JournalRecord>>,
}

impl RequestJournal {
    /// Keeps the journal under `directory` (`directory/jev` is created by the
    /// first write) and sends through `transport`.
    pub fn new(directory: &Path, transport: HttpTransport) -> Self {
        Self {
            directory: directory.join(SERVICE),
            transport,
            records: Mutex::new(Vec::new()),
        }
    }

    /// Every request answered so far, sent or reused, in order
    /// (`model_api.py:101-108`), as a copy: nothing is held on to, so the
    /// caller may go on to `summary` or `request`.
    pub fn records(&self) -> Vec<JournalRecord> {
        self.locked().clone()
    }

    /// The records behind their lock, shared by `records`, `summary` and
    /// `account`; a lock a panic left behind is taken over.
    fn locked(&self) -> MutexGuard<'_, Vec<JournalRecord>> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The reference's `summary` (`model_api.py:113-125`) over the records of
    /// `service`: the token sums, `requests`, `reused_requests`, the sum of
    /// the provider costs when every record reports one, and the models that
    /// answered, sorted and unique.
    pub fn summary(&self, service: &str) -> JournalSummary {
        let mut tokens = TokenUsage::default();
        let (mut requests, mut reused_requests) = (0, 0);
        let mut provider_cost_usd = Some(0.0);
        let mut models = BTreeSet::new();
        for record in self
            .locked()
            .iter()
            .filter(|record| record.service == service)
        {
            tokens.add(&record.usage);
            requests += 1;
            reused_requests += usize::from(record.reused);
            provider_cost_usd = match (provider_cost_usd, record.provider_cost_usd) {
                (Some(total), Some(cost)) => Some(total + cost),
                _ => None,
            };
            if let Some(model) = record
                .actual_model
                .as_deref()
                .filter(|model| !model.is_empty())
            {
                models.insert(model.to_owned());
            }
        }
        JournalSummary {
            input_tokens: tokens.input_tokens,
            cached_input_tokens: tokens.cached_input_tokens,
            cache_write_input_tokens: tokens.cache_write_input_tokens,
            output_tokens: tokens.output_tokens,
            reasoning_output_tokens: tokens.reasoning_output_tokens,
            requests,
            reused_requests,
            provider_cost_usd,
            actual_models: models.into_iter().collect(),
        }
    }

    /// Appends the record of an answered request (`model_api.py:101-108`).
    fn account(&self, key: &Key, reused: bool, stored: &Json) {
        self.locked().push(JournalRecord {
            service: SERVICE.to_owned(),
            reused,
            payload_sha256: key.digest.clone(),
            usage: token_usage(stored),
            provider_cost_usd: stored
                .get("usage")
                .and_then(|usage| usage.get("cost"))
                .and_then(Json::as_f64),
            actual_model: stored
                .get("model")
                .and_then(Json::as_str)
                .map(str::to_owned),
        });
    }

    /// What the reference's loop does with one attempt that has ended with a
    /// body that arrived intact and is UTF-8 (`model_api.py:73-91`): its file,
    /// and for a 200 the record, completed when the body is a response.  An
    /// attempt whose body did not arrive intact gets its file only.  A file
    /// that cannot be written is the error that ends the request, as the
    /// reference's uncaught `OSError`.
    fn attempt(
        &self,
        key: &Key,
        number: usize,
        payload: &Payload,
        record: &AttemptRecord,
        progress: &mut Progress,
    ) -> Result<(), JudgeError> {
        let mut value = Object::with_capacity(4);
        value.insert(
            "status",
            record
                .status
                .map_or(Value::Null, |status| Value::Int(i64::from(status))),
        );
        value.insert(
            "error",
            record
                .error
                .as_ref()
                .map_or(Value::Null, |kind| Value::Str(class_name(kind).to_owned())),
        );
        value.insert("seconds", Value::Float(record.elapsed.as_secs_f64()));
        value.insert(
            "body",
            if record.error.is_some() {
                Value::Null
            } else {
                Value::Str(String::from_utf8_lossy(&record.body).into_owned())
            },
        );
        write_json(&key.attempt(number), &value)?;
        progress.status = record.status;
        progress.failure = record.error.as_ref().map(class_name);
        // The record is for a 200 whose body arrived intact, as
        // `model_api.py:82-85` reads `raw`; an attempt that ended with an
        // error keeps its file only.
        if record.status != Some(200) || record.error.is_some() {
            return Ok(());
        }
        let body = String::from_utf8_lossy(&record.body);
        let stored = response_object(&body).map(|mut stored| {
            redact_strings(&mut stored, self.transport.api_key());
            stored
        });
        let path = key.record();
        let mut value = Object::with_capacity(4);
        value.insert("endpoint", Value::Str(self.transport.endpoint().to_owned()));
        value.insert("request", payload.to_value());
        value.insert("raw_response", Value::Str(body.into_owned()));
        write_json(&path, &value)?;
        match stored {
            Some(stored) => {
                value.insert("response", native(&stored));
                write_json(&path, &value)?;
                progress.stored = Some(stored);
            }
            None => log::error!(
                "Provider returned an invalid successful response: {}",
                path.display()
            ),
        }
        Ok(())
    }
}

impl Transport for RequestJournal {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        let key = Key::of(&self.directory, self.transport.endpoint(), payload);
        if let Some((response, stored)) = key.read()? {
            self.account(&key, true, &stored);
            return Ok(response);
        }
        let mut progress = Progress::default();
        let mut number = key.attempts_present();
        // Whether the last attempt went unwritten for a body that is not UTF-8.
        let mut unwritten = false;
        let result = self.transport.request_observed(payload, &mut |record| {
            // `model_api.py:70`: `response.text()` fails on a body that is
            // not UTF-8 before the status is examined, and `post` writes nothing.
            unwritten = std::str::from_utf8(&record.body).is_err();
            if unwritten {
                return Ok(());
            }
            number += 1;
            self.attempt(&key, number, payload, &record, &mut progress)
        });
        let failure = |status: String, error: String| {
            format!(
                "{SERVICE} request failed: HTTP {status}, {error}; see {}",
                self.directory.display()
            )
        };
        match result {
            Ok(response) => {
                let status = progress.status;
                if status == Some(200) {
                    return match progress.stored {
                        // `model_api.py:86-89`: the body was no response; its record stays as it is, and the path was logged.
                        Some(stored) => {
                            self.account(&key, false, &stored);
                            Ok(response)
                        }
                        None => Err(undecodable()),
                    };
                }
                // `model_api.py:82`, `:93-97`: any other status is no success, retryable or not.
                log::error!(
                    "{}",
                    failure(
                        status.map_or_else(|| "None".to_owned(), |status| status.to_string()),
                        "None".to_owned()
                    )
                );
                Err(status.map_or_else(undecodable, |status| JudgeError::Fatal {
                    reason: FatalReason::Status { status },
                }))
            }
            Err(error) => {
                // `model_api.py:93-97` follows an attempt that failed. It is
                // not reached for an intact 200 whose body was no response:
                // the reference raised its `ValueError` first (`:86-89`). Nor
                // for a body that is not UTF-8, which ended the request with
                // nothing written.
                let intact_200 = progress.status == Some(200) && progress.failure.is_none();
                if !intact_200 && !unwritten {
                    log::error!(
                        "{}",
                        failure(
                            progress
                                .status
                                .map_or_else(|| "None".to_owned(), |status| status.to_string()),
                            progress
                                .failure
                                .map_or_else(|| "None".to_owned(), str::to_owned)
                        )
                    );
                }
                Err(error)
            }
        }
    }

    fn canceller(&self) -> Option<Canceller> {
        self.transport.canceller()
    }

    fn end_round(&self) {
        self.transport.end_round()
    }
}

/// The token counts of one response, as the reference's `token_usage` reads
/// them (`model_api.py:22-36`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenUsage {
    /// `input_tokens`, or `prompt_tokens` when that key is not there.
    pub input_tokens: usize,
    /// `cached_tokens` of `input_tokens_details`, or of
    /// `prompt_tokens_details` when the first is not there or empty.
    pub cached_input_tokens: usize,
    /// `cache_write_tokens`, from the same details object.
    pub cache_write_input_tokens: usize,
    /// `output_tokens`, or `completion_tokens` when that key is not there.
    pub output_tokens: usize,
    /// `reasoning_tokens` of `output_tokens_details`, or of
    /// `completion_tokens_details` when the first is not there or empty.
    pub reasoning_output_tokens: usize,
}

impl TokenUsage {
    fn add(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.cache_write_input_tokens = self
            .cache_write_input_tokens
            .saturating_add(other.cache_write_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_output_tokens = self
            .reasoning_output_tokens
            .saturating_add(other.reasoning_output_tokens);
    }
}

/// One answered request of the journal (`model_api.py:101-108`).
#[derive(Debug, Clone, PartialEq)]
pub struct JournalRecord {
    /// The service asked: always `"jev"` here.
    pub service: String,
    /// Whether a record answered it instead of a request being sent.
    pub reused: bool,
    /// The request's digest, the name of its files.
    pub payload_sha256: String,
    /// The tokens the response reported.
    pub usage: TokenUsage,
    /// `usage.cost` of the response, when it reported one.
    pub provider_cost_usd: Option<f64>,
    /// The `model` the response named, when it named one.
    pub actual_model: Option<String>,
}

/// The reference's `summary` (`model_api.py:113-125`).
#[derive(Debug, Clone, PartialEq)]
pub struct JournalSummary {
    /// Input tokens over the records.
    pub input_tokens: usize,
    /// Cached input tokens over the records.
    pub cached_input_tokens: usize,
    /// Cache-write tokens over the records.
    pub cache_write_input_tokens: usize,
    /// Output tokens over the records.
    pub output_tokens: usize,
    /// Reasoning tokens over the records.
    pub reasoning_output_tokens: usize,
    /// The records of the service.
    pub requests: usize,
    /// Those of them a record answered.
    pub reused_requests: usize,
    /// The provider cost over the records; `None` as soon as one of them
    /// reports none.
    pub provider_cost_usd: Option<f64>,
    /// The models that answered, sorted and without repeats.
    pub actual_models: Vec<String>,
}

/// A request's place in the journal: the directory of the service and the
/// digest of the request (`model_api.py:48-49`).
struct Key {
    directory: PathBuf,
    digest: String,
}

impl Key {
    /// The key of `payload` posted to `endpoint`.
    fn of(directory: &Path, endpoint: &str, payload: &Payload) -> Self {
        let keyed = Value::Array(vec![Value::Str(endpoint.to_owned()), payload.to_value()]);
        let mut digest = String::with_capacity(64);
        for byte in Sha256::digest(sag2_json::compact_json(&keyed)) {
            write!(digest, "{byte:02x}").expect("writing into a String cannot fail");
        }
        Self {
            directory: directory.to_owned(),
            digest,
        }
    }

    /// `<digest>.json`, the record of a successful response.
    fn record(&self) -> PathBuf {
        self.directory.join(format!("{}.json", self.digest))
    }

    /// `<digest>.attempt-<nnnn>.json`, the file of attempt `number`.
    fn attempt(&self, number: usize) -> PathBuf {
        self.directory
            .join(format!("{}.attempt-{number:04}.json", self.digest))
    }

    /// The attempt files the request already has (`model_api.py:59`).
    fn attempts_present(&self) -> usize {
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return 0;
        };
        let prefix = format!("{}.attempt-", self.digest);
        entries
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(&prefix) && name.ends_with(".json")
            })
            .count()
    }

    /// The record's response, decoded, when there is a record (`model_api.py:50-57`).
    /// `Err` is [`FatalReason::Journal`], naming the record's path, for one
    /// that must be inspected first or cannot be read or parsed, and
    /// [`FatalReason::UndecodableBody`] for a stored response that is not a
    /// judge response; the log says the path for that one.
    fn read(&self) -> Result<Option<(Response, Json)>, JudgeError> {
        let path = self.record();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            // `path.exists()` (`model_api.py:50`) is false when a directory
            // on the way is no directory, as here.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(None);
            }
            // `path.read_text()` (`model_api.py:52`) raises the error's class, uncaught.
            Err(error) => return Err(unreadable(&path, io_class(&error))),
        };
        // `json.loads(..` of text that is not UTF-8 or not JSON raises its
        // own class, uncaught.
        let text =
            std::str::from_utf8(&bytes).map_err(|_| unreadable(&path, "UnicodeDecodeError"))?;
        let parsed =
            serde_json::from_str::<Json>(text).map_err(|_| unreadable(&path, "JSONDecodeError"))?;
        let Json::Object(mut record) = parsed else {
            return Err(inspect(&path));
        };
        let Some(stored) = record.remove("response") else {
            return Err(inspect(&path));
        };
        // The certification instrument's two fields must corroborate each
        // other: a corrupted or hand-edited record usually leaves one of them
        // stale, and replaying the decoded object alone would hide that.
        if let Some(raw_response) = record.get("raw_response") {
            let parsed = raw_response
                .as_str()
                .and_then(|raw_response| serde_json::from_str::<Json>(raw_response).ok());
            if parsed.as_ref() != Some(&stored) {
                log::error!(
                    "the saved response does not agree with raw_response: {}",
                    path.display()
                );
                return Err(journal(format!(
                    "the saved response does not match raw_response; inspect the record: {}",
                    path.display()
                )));
            }
        }
        let Json::Object(object) = stored else {
            return Err(inspect(&path));
        };
        // `sag2.py:901-903`: the counts the reference reads back from `data`,
        // when the stored response carries them.
        let http_attempts = object
            .get("http_attempts")
            .and_then(Json::as_u64)
            .and_then(|count| usize::try_from(count).ok());
        let failed_attempts = object
            .get("failed_attempts")
            .and_then(Json::as_object)
            .map(native_object)
            .unwrap_or_default();
        let mut response = decode_object(&object).inspect_err(|_| {
            log::error!(
                "the saved response is not a judge response: {}",
                path.display()
            );
        })?;
        response.http_attempts = http_attempts;
        response.failed_attempts = failed_attempts;
        Ok(Some((response, Json::Object(object))))
    }
}

/// What the attempts of a request left, as the observer goes.
#[derive(Default)]
struct Progress {
    /// The last ended attempt's response status, if a response arrived.
    status: Option<u16>,
    /// The class name of what ended the last attempt without a response or
    /// its whole body.
    failure: Option<&'static str>,
    /// The response object of the 200 that ended the request, when its body
    /// was one.
    stored: Option<Json>,
}

/// `token_usage` (`model_api.py:22-36`): each count under its first name and,
/// when that key is not there, its second; a details object is read only when
/// it is not empty; 0 when neither key is there or the value is not a
/// non-negative integer (the reference carries whatever it finds).
fn token_usage(response: &Json) -> TokenUsage {
    let usage = response.get("usage").and_then(Json::as_object);
    let field = |first: &str, second: &str| {
        usage
            .and_then(|usage| usage.get(first).or_else(|| usage.get(second)))
            .and_then(Json::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0)
    };
    let details = |first: &str, second: &str| {
        let present = |name: &str| {
            usage.and_then(|usage| usage.get(name)).filter(|details| {
                details
                    .as_object()
                    .is_some_and(|details| !details.is_empty())
            })
        };
        present(first).or_else(|| present(second))
    };
    let count = |details: Option<&Json>, key: &str| {
        details
            .and_then(|details| details.get(key))
            .and_then(Json::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0)
    };
    let input = details("input_tokens_details", "prompt_tokens_details");
    let output = details("output_tokens_details", "completion_tokens_details");
    TokenUsage {
        input_tokens: field("input_tokens", "prompt_tokens"),
        cached_input_tokens: count(input, "cached_tokens"),
        cache_write_input_tokens: count(input, "cache_write_tokens"),
        output_tokens: field("output_tokens", "completion_tokens"),
        reasoning_output_tokens: count(output, "reasoning_tokens"),
    }
}

/// Whether a 200's body is a response (`model_api.py:85-89`): a JSON object
/// whose `error` is absent or false as Python reads it.
fn response_object(body: &str) -> Option<Json> {
    let parsed = serde_json::from_str::<Json>(body).ok()?;
    match &parsed {
        Json::Object(object) if object.get("error").is_none_or(|error| !truthy(error)) => {}
        _ => return None,
    }
    Some(parsed)
}

/// Replace the API key with `<REDACTED>` in every string of a parsed body,
/// object keys included.
///
/// The transport redacts the received bytes, which cannot see an escaped echo
/// (`\u0074…`) that JSON parsing turns back into the key; the journal promises
/// neither file holds the key, so the decoded `response` is redacted too.
fn redact_strings(value: &mut Json, api_key: &str) {
    if api_key.is_empty() {
        return;
    }
    match value {
        Json::String(text) => {
            if text.contains(api_key) {
                *text = text.replace(api_key, REDACTED);
            }
        }
        Json::Array(items) => {
            for item in items.iter_mut() {
                redact_strings(item, api_key);
            }
        }
        Json::Object(object) => {
            let mut renamed = Map::with_capacity(object.len());
            for (key, mut value) in std::mem::take(object) {
                redact_strings(&mut value, api_key);
                let key = if key.contains(api_key) {
                    key.replace(api_key, REDACTED)
                } else {
                    key
                };
                renamed.insert(key, value);
            }
            *object = renamed;
        }
        Json::Null | Json::Bool(_) | Json::Number(_) => {}
    }
}

/// `bool(value)` of a JSON value: false for `null`, `false`, every zero,
/// `""`, `{}` and `[]`, true for everything else.
fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(boolean) => *boolean,
        Json::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Json::String(text) => !text.is_empty(),
        Json::Array(items) => !items.is_empty(),
        Json::Object(object) => !object.is_empty(),
    }
}

/// The `sag2` value of a parsed JSON value.
fn native(value: &Json) -> Value {
    match value {
        Json::Null => Value::Null,
        Json::Bool(boolean) => Value::Bool(*boolean),
        Json::Number(number) => number
            .as_i64()
            .map(Value::Int)
            .or_else(|| number.as_f64().map(Value::Float))
            .unwrap_or(Value::Null),
        Json::String(text) => Value::Str(text.clone()),
        Json::Array(items) => Value::Array(items.iter().map(native).collect()),
        Json::Object(object) => Value::Object(native_object(object)),
    }
}

fn native_object(object: &Map<String, Json>) -> Object {
    let mut converted = Object::with_capacity(object.len());
    for (key, value) in object {
        converted.insert(key.clone(), native(value));
    }
    converted
}

/// The name the reference's attempt file carries for a transport failure: the
/// class its `except` clause names (`model_api.py:71`).  Anything but a
/// timeout is a connection failure to the reference.
fn class_name(kind: &TransportKind) -> &'static str {
    match kind {
        TransportKind::Timeout => "TimeoutError",
        _ => "ClientConnectionError",
    }
}

fn undecodable() -> JudgeError {
    JudgeError::Fatal {
        reason: FatalReason::UndecodableBody,
    }
}

/// A failure of the journal's files that ends the request for good, as the
/// reference's uncaught exceptions in `post` do.
fn journal(detail: String) -> JudgeError {
    JudgeError::Fatal {
        reason: FatalReason::Journal { detail },
    }
}

/// `model_api.py:53-56`: the saved record has no response to replay.
fn inspect(path: &Path) -> JudgeError {
    journal(format!(
        "Inspect the saved successful HTTP response before retrying: {}",
        path.display()
    ))
}

/// What the reference's `json.loads(path.read_text())` (`model_api.py:52`)
/// dies on: the error's class, and the record's path.
fn unreadable(path: &Path, class: &str) -> JudgeError {
    journal(format!("{class}: '{}'", path.display()))
}

/// The class `path.read_text()` raises for this error, as the reference's
/// `type(exc).__name__` names it (`model_api.py:52`, `:72`).
fn io_class(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::PermissionDenied => "PermissionError",
        io::ErrorKind::IsADirectory => "IsADirectoryError",
        _ => "OSError",
    }
}

/// A directory that could not be made or a file that could not be written, as
/// the reference's uncaught `OSError` names it (`model_api.py:16-19`,
/// `:73-91`): the error, and the path.
fn unwritable(path: &Path, error: &io::Error) -> JudgeError {
    journal(format!("{error}: '{}'", path.display()))
}

/// `write_json` (`model_api.py:15-20`): the directory is created, the text
/// goes to `<name>.tmp` beside the file and is renamed over it.  A rename
/// that fails leaves the temporary file, as the reference does.  A step that
/// fails is the error that ends the request, naming what failed — as the
/// reference's `OSError` does (`:16-19`): the directory it could not make,
/// the temporary it could not write, or the file it could not rename over.
fn write_json(path: &Path, object: &Object) -> Result<(), JudgeError> {
    let directory = path
        .parent()
        .expect("a journal file is under its directory");
    fs::create_dir_all(directory).map_err(|error| unwritable(directory, &error))?;
    let mut text = String::new();
    write_object(object, 0, &mut text);
    text.push('\n');
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, text).map_err(|error| unwritable(&temporary, &error))?;
    fs::rename(&temporary, path).map_err(|error| unwritable(path, &error))
}

/// `json.dumps(value, ensure_ascii=False, indent=2)` without the final
/// newline: two spaces per level, `": "` after a key, `{}` and `[]` for the
/// empty containers.
fn write_pretty(value: &Value, depth: usize, out: &mut String) {
    match value {
        Value::Object(object) => write_object(object, depth, out),
        Value::Array(items) if !items.is_empty() => {
            out.push_str("[\n");
            for (index, value) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(",\n");
                }
                push_indent(depth + 1, out);
                write_pretty(value, depth + 1, out);
            }
            out.push('\n');
            push_indent(depth, out);
            out.push(']');
        }
        value => value
            .write_compact(out)
            .expect("writing JSON into a String cannot fail"),
    }
}

fn write_object(object: &Object, depth: usize, out: &mut String) {
    if object.is_empty() {
        out.push_str("{}");
        return;
    }
    out.push_str("{\n");
    for (index, (key, value)) in object.iter().enumerate() {
        if index > 0 {
            out.push_str(",\n");
        }
        push_indent(depth + 1, out);
        Value::Str(key.to_owned())
            .write_compact(out)
            .expect("writing JSON into a String cannot fail");
        out.push_str(": ");
        write_pretty(value, depth + 1, out);
    }
    out.push('\n');
    push_indent(depth, out);
    out.push('}');
}

fn push_indent(depth: usize, out: &mut String) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

#[cfg(test)]
mod tests {
    use super::{token_usage, write_pretty, Json, Object, TokenUsage, Value};

    #[test]
    fn usage_is_read_under_either_name() {
        // The values are the reference's own, from its `token_usage`
        // (`T10-vector-reference-stdlib.log`).
        let usage =
            |body: &str| token_usage(&serde_json::from_str::<Json>(body).expect("a response"));
        assert_eq!(
            usage(
                r#"{"usage":{"prompt_tokens":11,"completion_tokens":22,"prompt_tokens_details":{"cached_tokens":3},"completion_tokens_details":{"reasoning_tokens":4}}}"#
            ),
            TokenUsage {
                input_tokens: 11,
                cached_input_tokens: 3,
                cache_write_input_tokens: 0,
                output_tokens: 22,
                reasoning_output_tokens: 4
            }
        );
        assert_eq!(
            usage(
                r#"{"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":7,"cache_write_tokens":2},"output_tokens":5,"output_tokens_details":{"reasoning_tokens":1}}}"#
            ),
            TokenUsage {
                input_tokens: 100,
                cached_input_tokens: 7,
                cache_write_input_tokens: 2,
                output_tokens: 5,
                reasoning_output_tokens: 1
            }
        );
        assert_eq!(
            usage(
                r#"{"usage":{"prompt_tokens":4,"completion_tokens":6,"prompt_tokens_details":{"cached_tokens":1,"cache_write_tokens":8},"completion_tokens_details":{"reasoning_tokens":2}}}"#
            ),
            TokenUsage {
                input_tokens: 4,
                cached_input_tokens: 1,
                cache_write_input_tokens: 8,
                output_tokens: 6,
                reasoning_output_tokens: 2
            }
        );
        assert_eq!(usage(r#"{"model":"jev-1"}"#), TokenUsage::default());
    }

    #[test]
    fn an_empty_details_object_falls_through_and_a_present_name_is_the_one_read() {
        let usage =
            |body: &str| token_usage(&serde_json::from_str::<Json>(body).expect("a response"));
        // `usage.get(..) or usage.get(..) or {}`: an empty object is as absent.
        assert_eq!(
            usage(
                r#"{"usage":{"prompt_tokens":4,"input_tokens_details":{},"prompt_tokens_details":{"cached_tokens":1}}}"#
            )
            .cached_input_tokens,
            1
        );
        // `usage.get("input_tokens", usage.get("prompt_tokens", 0))`: the key
        // that is there is read, whatever its value.
        assert_eq!(
            usage(r#"{"usage":{"input_tokens":0,"prompt_tokens":9}}"#).input_tokens,
            0
        );
        assert_eq!(
            usage(r#"{"usage":{"input_tokens":"9","prompt_tokens":9}}"#).input_tokens,
            0
        );
    }

    #[test]
    fn a_file_is_formatted_as_the_reference_formats_it() {
        // The texts are the reference's `write_json` output
        // (`T10-vector-reference-stdlib.log`), without the final newline.
        let mut attempt = Object::new();
        attempt.insert("status", Value::Int(500));
        attempt.insert("error", Value::Null);
        attempt.insert("seconds", Value::Float(0.5));
        attempt.insert("body", Value::Str("x \"q\"\n".to_owned()));
        assert_eq!(
            formatted(&Value::Object(attempt)),
            "{\n  \"status\": 500,\n  \"error\": null,\n  \"seconds\": 0.5,\n  \"body\": \"x \\\"q\\\"\\n\"\n}"
        );

        let mut request = Object::new();
        request.insert("model", Value::Str("m".to_owned()));
        request.insert("state", Value::Str("{}".to_owned()));
        request.insert("questions", Value::Object(Object::new()));
        let mut response = Object::new();
        response.insert("a", Value::Int(1));
        response.insert("b", Value::Array(Vec::new()));
        response.insert("c", Value::Object(Object::new()));
        response.insert(
            "d",
            Value::Array(vec![Value::Int(1), Value::Object(Object::new())]),
        );
        let mut record = Object::new();
        record.insert("endpoint", Value::Str("http://h/systemone".to_owned()));
        record.insert("request", Value::Object(request));
        record.insert("raw_response", Value::Str("{\"a\": 1}".to_owned()));
        record.insert("response", Value::Object(response));
        assert_eq!(
            formatted(&Value::Object(record)),
            "{\n  \"endpoint\": \"http://h/systemone\",\n  \"request\": {\n    \"model\": \"m\",\n    \"state\": \"{}\",\n    \"questions\": {}\n  },\n  \"raw_response\": \"{\\\"a\\\": 1}\",\n  \"response\": {\n    \"a\": 1,\n    \"b\": [],\n    \"c\": {},\n    \"d\": [\n      1,\n      {}\n    ]\n  }\n}"
        );
    }

    fn formatted(value: &Value) -> String {
        let mut text = String::new();
        write_pretty(value, 0, &mut text);
        text
    }
}
