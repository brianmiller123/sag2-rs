//! [`HttpTransport`]: the reference's retry loop over HTTP.

use std::cell::RefCell;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use reqwest::redirect::{Attempt, Policy};
use reqwest::{Client, StatusCode};
use sag2::{
    Canceller, FatalReason, JudgeError, Object, Payload, Response, Transport, TransportKind, Value,
};
use tokio::sync::watch;
use url::Url;

use crate::cancel::Cancel;
use crate::decode::decode_response;

/// Sleeps for one backoff delay.  `Err` ends the request at once; the default
/// sleeper's only error is [`JudgeError::Cancelled`], when the owner's channel
/// or a round open on the thread was latched during the wait.
pub type Sleeper = Arc<dyn Fn(Duration) -> Result<(), JudgeError> + Send + Sync>;

/// The statuses retried against the limited budget (`sag2.py:790-791`); 499 is
/// not among them.
const LIMITED_STATUSES: [u16; 6] = [408, 429, 500, 502, 503, 504];
/// The limited-retry budget (`limited_retries < 3`).
const LIMITED_RETRIES: u32 = 3;
/// The longest backoff delay (`min(30, ...)`).
const LONGEST_DELAY: Duration = Duration::from_secs(30);
/// The whole request's retry budget by default: ten minutes, SAG-Wiki's
/// `retry_total_secs` default (`protocol/src/runtime.rs:83`).  Past it no
/// attempt starts, so one request cannot retry for ever.
pub(crate) const DEFAULT_RETRY_TOTAL: Duration = Duration::from_secs(600);
/// The redirects one attempt may run into, the reference session's
/// `max_redirects`: the tenth of them ends the request.
const MAX_REDIRECTS: usize = 10;
/// What replaces the API key in a reported body.
const REDACTED: &[u8] = b"<REDACTED>";

/// Why a judge transport cannot be built: its configuration cannot be read,
/// or what it read is unusable.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigError {
    /// The endpoint, after the reference's normalisation, is not an absolute
    /// `http` or `https` URL.
    InvalidEndpoint {
        /// The endpoint as it was given.
        endpoint: String,
        /// What is wrong with it.
        reason: String,
    },
    /// The API key cannot be sent in an `Authorization` header.
    InvalidApiKey {
        /// What is wrong with it; never the key itself.
        reason: String,
    },
    /// A variable the configuration reads is not there.
    Missing {
        /// Its name.
        name: String,
    },
    /// The env file cannot be read.
    EnvFile {
        /// Its path as it was given.
        path: String,
        /// What is wrong with it.
        reason: String,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEndpoint { endpoint, reason } => write!(
                formatter,
                "endpoint `{endpoint}` is not an http or https URL: {reason}"
            ),
            Self::InvalidApiKey { reason } => write!(
                formatter,
                "the API key cannot be sent in a header: {reason}"
            ),
            Self::Missing { name } => write!(formatter, "{name} is not set"),
            Self::EnvFile { path, reason } => {
                write!(formatter, "the env file `{path}` cannot be read: {reason}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// One attempt of a request, handed to the observer of
/// [`HttpTransport::request_observed`] once the attempt has ended.  An
/// attempt the cancel channel cuts short ends none.
#[derive(Debug)]
#[non_exhaustive]
pub struct AttemptRecord {
    /// The attempt's number, from 1.
    pub attempt: u32,
    /// The response status; `None` when no response arrived.
    pub status: Option<u16>,
    /// What ended an attempt that got no response or not its whole body;
    /// `None` otherwise.
    pub error: Option<TransportKind>,
    /// From sending the request to the end of the response or of the failure.
    pub elapsed: Duration,
    /// The response body as received, every occurrence of the API key
    /// replaced by `<REDACTED>`; empty when the body did not arrive in full.
    pub body: Vec<u8>,
}

/// A [`Transport`] that posts to a JEV endpoint over HTTP with the retry
/// loop of the reference (`sag2.py:782-815`); the crate's documentation has
/// the matrix.
///
/// One request, including every retry and every delay between them, is
/// bounded by ten minutes, SAG-Wiki's `retry_total_secs` default;
/// [`HttpTransport::with_retry_total`] changes it.  Past it no attempt starts
/// and the request ends with [`JudgeError::Deadline`], so a 499 that never
/// stops counts as one bounded failure instead of an endless loop.
pub struct HttpTransport {
    endpoint: String,
    api_key: String,
    authorization: HeaderValue,
    timeout: Duration,
    /// The whole request's retry budget, attempts and delays together.
    retry_total: Duration,
    /// The channel requests listen to, read afresh at every attempt and
    /// delay: [`HttpTransport::with_cancel`] may replace it after an engine
    /// was already built with the previous one.
    cancel: Arc<RwLock<Cancel>>,
    sleeper: Option<Sleeper>,
    /// The runtime of the last request, kept while its connections stay
    /// usable.  A request that ends cancelled, with a connection failure or
    /// timeout, or with a response body that was cut off, discards it:
    /// dropping the runtime closes every connection it held, so nothing such
    /// a request left in flight stays there.  A response received in full
    /// leaves it, whatever its status made of the request.
    engine: Mutex<Option<Arc<Engine>>>,
}

/// The runtime and the HTTP client a transport builds for a request that
/// finds none, and reuses from then on.
struct Engine {
    runtime: Arc<tokio::runtime::Runtime>,
    client: Client,
    default_sleeper: Sleeper,
}

thread_local! {
    /// The rounds open on this thread, innermost last: [`sag2::Transport::canceller`]
    /// pushes one, [`sag2::Transport::end_round`] pops it, and a request listens
    /// to every round on the stack — its own and the ones enclosing it.  Rounds
    /// do not nest in this workspace, and debug builds assert it: `canceller`
    /// refuses to open a round over an open one.
    static ROUNDS: RefCell<Rounds> = RefCell::new(Rounds::new());
}

/// The rounds open on one thread and the channel every round's handle signals
/// when it is latched, so that a request waits for "any of them latched" with
/// one subscription.
struct Rounds {
    open: Vec<Cancel>,
    latched: watch::Sender<()>,
}

impl Rounds {
    fn new() -> Self {
        Rounds {
            open: Vec::new(),
            latched: watch::channel(()).0,
        }
    }
}

/// A subscription to the latching of any round open on this thread.
fn round_latches() -> watch::Receiver<()> {
    ROUNDS.with(|rounds| rounds.borrow().latched.subscribe())
}

/// Resolves once any round open on this thread is latched: the request's own
/// or one enclosing it.
async fn round_cancelled(latched: &mut watch::Receiver<()>) {
    let any_latched =
        |_: &()| ROUNDS.with(|rounds| rounds.borrow().open.iter().any(Cancel::latched));
    // The sender is this thread's own state, which outlives every request
    // the thread runs; the wait has no other end.
    if latched.wait_for(any_latched).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// What one attempt ended with.
enum Reply {
    /// No response arrived.
    Failed { failure: Failure },
    /// A response arrived; its body may not have in full, or not before the
    /// attempt's timeout.
    Answered {
        status: u16,
        retry_after: Option<Duration>,
        json: bool,
        body: Result<Vec<u8>, Failure>,
    },
}

/// How an attempt failed at the connection level: the two classes the
/// reference's loop names (`sag2.py:804-805`).  Before a response arrives it
/// catches both; after the headers only a timeout is still caught
/// ([`body_ended`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Timeout,
    Connection,
}

impl Failure {
    fn of(error: &reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout
        } else {
            Self::Connection
        }
    }

    fn kind(self) -> TransportKind {
        match self {
            Self::Timeout => TransportKind::Timeout,
            Self::Connection => TransportKind::Connection,
        }
    }

    /// The reference's `failures` key for this failure.
    fn counted_as(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Connection => "connection",
        }
    }
}

impl Reply {
    fn status(&self) -> Option<u16> {
        match self {
            Self::Failed { .. } => None,
            Self::Answered { status, .. } => Some(*status),
        }
    }

    fn failure(&self) -> Option<Failure> {
        match self {
            Self::Failed { failure } => Some(*failure),
            Self::Answered {
                body: Err(failure), ..
            } => Some(*failure),
            Self::Answered { body: Ok(_), .. } => None,
        }
    }

    fn body(&self) -> &[u8] {
        match self {
            Self::Failed { .. } | Self::Answered { body: Err(_), .. } => &[],
            Self::Answered { body: Ok(body), .. } => body,
        }
    }
}

/// The last redirect status of an attempt that ran out of redirects.
#[derive(Debug)]
struct RedirectsExhausted(StatusCode);

impl fmt::Display for RedirectsExhausted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "more than {MAX_REDIRECTS} redirects, the last one HTTP {}",
            self.0.as_u16()
        )
    }
}

impl std::error::Error for RedirectsExhausted {}

impl HttpTransport {
    /// Creates the transport for `api_key` at `endpoint`, normalised as the
    /// reference does (`sag2.py:768`, `:772-773`): every trailing slash is dropped,
    /// then `/systemone` is appended unless the endpoint ends in `/decisions`
    /// or `/systemone`.  `timeout` bounds each attempt from its first byte to
    /// the end of its response; its expiry is a timeout.
    pub fn new(endpoint: &str, api_key: &str, timeout: Duration) -> Result<Self, ConfigError> {
        let normalized = normalize_endpoint(endpoint);
        let parsed = normalized
            .parse::<Url>()
            .map_err(|error| ConfigError::InvalidEndpoint {
                endpoint: endpoint.to_owned(),
                reason: error.to_string(),
            })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ConfigError::InvalidEndpoint {
                endpoint: endpoint.to_owned(),
                reason: "only http and https are accepted".to_owned(),
            });
        }
        let authorization =
            HeaderValue::from_str(&format!("Bearer {api_key}")).map_err(|error| {
                ConfigError::InvalidApiKey {
                    reason: error.to_string(),
                }
            })?;
        Ok(Self {
            endpoint: normalized,
            api_key: api_key.to_owned(),
            authorization,
            timeout,
            retry_total: DEFAULT_RETRY_TOTAL,
            cancel: Arc::new(RwLock::new(Cancel::new())),
            sleeper: None,
            engine: Mutex::new(None),
        })
    }

    /// Bounds one request, retries and delays together, by `retry_total`
    /// (SAG-Wiki `retry_total_secs`, `models.rs:265`).
    ///
    /// The budget starts with the request's first attempt.  Once it has
    /// passed, no further attempt starts and the request ends with
    /// [`JudgeError::Deadline`]; an attempt in flight is not interrupted, but
    /// its own timeout is clamped to what is left.  A delay is shortened to
    /// the remaining budget, and the cancellation channel still ends it
    /// early.  A zero budget expires before the first attempt, so nothing is
    /// sent.
    pub fn with_retry_total(self, retry_total: Duration) -> Self {
        Self {
            retry_total,
            ..self
        }
    }

    /// Lets `cancel` stop this transport's requests, including one already in
    /// flight and the delay between attempts: the request paths read the
    /// channel afresh, so applying it after the engine exists still works.
    pub fn with_cancel(self, cancel: Cancel) -> Self {
        *self
            .cancel
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = cancel;
        self
    }

    /// The channel the transport listens to now.
    fn current_cancel(&self) -> Cancel {
        self.cancel
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replaces the wait between attempts.  The default sleeps on the
    /// transport's runtime, cut short by the cancel channel.
    pub fn with_sleeper(self, sleeper: Sleeper) -> Self {
        Self {
            sleeper: Some(sleeper),
            ..self
        }
    }

    /// The endpoint requests are posted to, normalised as the reference does.
    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The key requests are authorized with; the journal redacts it from a
    /// decoded response as well as from the received bytes.
    pub(crate) fn api_key(&self) -> &str {
        &self.api_key
    }

    /// Sends `payload` with the reference's retry loop, handing `observer`
    /// one record per attempt that ended, before deciding what follows it.
    /// An attempt the cancel channel cuts short ends no record: the call
    /// returns [`JudgeError::Cancelled`] and leaves nothing in flight.  An
    /// observer that fails ends the request with its error at once: the
    /// reply is not examined, nothing is retried and no delay follows.
    pub fn request_observed(
        &self,
        payload: &Payload,
        observer: &mut dyn FnMut(AttemptRecord) -> Result<(), JudgeError>,
    ) -> Result<Response, JudgeError> {
        self.run(payload, Some(observer))
    }

    /// [`Self::request_observed`] with nobody watching: no attempt record is
    /// built and no body redacted.
    fn run(
        &self,
        payload: &Payload,
        observer: Option<&mut dyn FnMut(AttemptRecord) -> Result<(), JudgeError>>,
    ) -> Result<Response, JudgeError> {
        let engine = self.engine()?;
        let result = self.retry(&engine, Bytes::from(payload.to_bytes()), observer);
        if matches!(
            result,
            Err(JudgeError::Transport { .. } | JudgeError::Cancelled)
        ) {
            self.discard(&engine);
        }
        result
    }

    /// The loop of `sag2.py:782-815`, on `engine`.
    fn retry(
        &self,
        engine: &Engine,
        body: Bytes,
        mut observer: Option<&mut dyn FnMut(AttemptRecord) -> Result<(), JudgeError>>,
    ) -> Result<Response, JudgeError> {
        let sleeper = self.sleeper.as_ref().unwrap_or(&engine.default_sleeper);
        let mut failures = Object::new();
        let (mut attempt, mut limited_retries) = (0, 0);
        let mut round = round_latches();
        // SAG-Wiki `models.rs:265`: the budget covers every attempt and every
        // delay of this request together.
        let deadline = Instant::now();
        loop {
            let remaining = self.retry_total.saturating_sub(deadline.elapsed());
            if remaining.is_zero() {
                return Err(JudgeError::Deadline {
                    limit: self.retry_total,
                });
            }
            attempt += 1;
            let started = Instant::now();
            let reply = engine.runtime.block_on(self.send(
                &engine.client,
                body.clone(),
                &mut round,
                remaining,
            ))?;
            if let Some(observer) = observer.as_mut() {
                observer(AttemptRecord {
                    attempt,
                    status: reply.status(),
                    error: reply.failure().map(Failure::kind),
                    elapsed: started.elapsed(),
                    body: redact(reply.body(), &self.api_key),
                })?;
            }
            match reply {
                Reply::Failed { failure } => {
                    transport_failure(&mut failures, failure, attempt, &mut limited_retries)?;
                }
                Reply::Answered {
                    status,
                    retry_after,
                    json,
                    body,
                } => {
                    let limited = LIMITED_STATUSES.contains(&status);
                    if status == 499 || (limited && limited_retries < LIMITED_RETRIES) {
                        // `sag2.py:792-797`: the status is counted first, and
                        // only a body that arrived lets it spend a limited
                        // retry.
                        count(&mut failures, &format!("http_{status}"));
                        match body {
                            Err(failure) => {
                                body_ended(&mut failures, failure, attempt, &mut limited_retries)?;
                            }
                            Ok(_) if status != 499 => limited_retries += 1,
                            Ok(_) => {}
                        }
                    } else if limited {
                        return Err(JudgeError::Retryable {
                            status,
                            attempt,
                            retry_after,
                        });
                    } else if !(200..300).contains(&status) {
                        return Err(JudgeError::Fatal {
                            reason: FatalReason::Status { status },
                        });
                    } else {
                        match body {
                            Ok(body) if json => {
                                let mut response = decode_response(&body)?;
                                response.http_attempts = Some(attempt as usize);
                                response.failed_attempts = failures;
                                return Ok(response);
                            }
                            Ok(_) => {
                                return Err(JudgeError::Fatal {
                                    reason: FatalReason::UndecodableBody,
                                });
                            }
                            Err(failure) => {
                                body_ended(&mut failures, failure, attempt, &mut limited_retries)?;
                            }
                        }
                    }
                }
            }
            let delay = backoff(attempt);
            let remaining = self.retry_total.saturating_sub(deadline.elapsed());
            if remaining.is_zero() {
                return Err(JudgeError::Deadline {
                    limit: self.retry_total,
                });
            }
            let delay = delay.min(remaining);
            log::warn!(
                "Jev request failed ({}); retry in {}s; no successful response counted",
                Value::Object(failures.clone()),
                delay.as_secs()
            );
            sleeper(delay)?;
        }
    }

    /// The runtime and client, built for the request that finds none.  When
    /// either cannot be built the request fails at once with
    /// `Transport { kind: Connection, attempt: 1 }`: an environment failure
    /// is not an attempt, and is not retried.
    fn engine(&self) -> Result<Arc<Engine>, JudgeError> {
        let mut engine = self
            .engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(engine) = engine.as_ref() {
            return Ok(Arc::clone(engine));
        }
        let built = Arc::new(Engine::new(self.timeout, Arc::clone(&self.cancel)).map_err(
            |reason| {
                log::error!("the judge transport could not start: {reason}");
                JudgeError::Transport {
                    kind: TransportKind::Connection,
                    attempt: 1,
                }
            },
        )?);
        *engine = Some(Arc::clone(&built));
        Ok(built)
    }

    /// Forgets `engine`, so that it is dropped with the request whose
    /// connection failed, timed out, was cancelled or got a cut-off body,
    /// with anything that request left in flight.
    fn discard(&self, engine: &Arc<Engine>) {
        let mut kept = self
            .engine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if kept
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, engine))
        {
            *kept = None;
        }
    }

    /// One attempt: the request and its response body, or the failure that
    /// ended either.  `Err` is [`JudgeError::Cancelled`] once the in-flight
    /// request was dropped — the owner's channel or a round on this thread
    /// ([`round_latches`]) was latched — or the fatal end of a request out of
    /// redirects.
    async fn send(
        &self,
        client: &Client,
        body: Bytes,
        round: &mut watch::Receiver<()>,
        remaining: Duration,
    ) -> Result<Reply, JudgeError> {
        let request = client
            .post(&self.endpoint)
            .header(CONTENT_TYPE, "application/json")
            .header(AUTHORIZATION, self.authorization.clone())
            // SAG-Wiki `models.rs:267`: an attempt cannot outlive the
            // request's budget either.
            .timeout(self.timeout.min(remaining))
            .body(body)
            .build()
            .expect("`new` validated the endpoint and the API key");
        let cancel = self.current_cancel();
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(JudgeError::Cancelled),
            _ = round_cancelled(round) => return Err(JudgeError::Cancelled),
            result = client.execute(request) => match result {
                Ok(response) => response,
                Err(error) => return outcome(&error).map(|failure| Reply::Failed { failure }),
            },
        };
        let status = response.status().as_u16();
        let retry_after = retry_after(response.headers().get(RETRY_AFTER));
        let json = is_json(response.headers().get(CONTENT_TYPE));
        let body = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(JudgeError::Cancelled),
            _ = round_cancelled(round) => return Err(JudgeError::Cancelled),
            result = response.bytes() => {
                result.map(|body| body.to_vec()).map_err(|error| Failure::of(&error))
            }
        };
        Ok(Reply::Answered {
            status,
            retry_after,
            json,
            body,
        })
    }
}

impl Engine {
    fn new(timeout: Duration, cancel: Arc<RwLock<Cancel>>) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(Arc::new)
            .map_err(|error| format!("the tokio runtime could not be built: {error}"))?;
        let client = Client::builder()
            .timeout(timeout)
            .redirect(redirect_policy())
            .build()
            .map_err(|error| format!("the HTTP client could not be built: {error}"))?;
        let default_sleeper: Sleeper = {
            let runtime = Arc::clone(&runtime);
            Arc::new(move |delay| {
                // Read afresh: the transport may have replaced the channel
                // after this engine was built.
                let cancel = cancel
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                let mut round = round_latches();
                runtime.block_on(sleep_or_cancel(delay, &cancel, &mut round))
            })
        };
        Ok(Self {
            runtime,
            client,
            default_sleeper,
        })
    }
}

impl Transport for HttpTransport {
    fn request(&self, payload: &Payload) -> Result<Response, JudgeError> {
        self.run(payload, None)
    }

    /// A handle bound to the round this call opens on the calling thread.  It
    /// latches a fresh channel that the requests made on that thread before
    /// [`end_round`](Self::end_round) pops the round listen to — the next
    /// request of the round, the one in flight and the delay before it — and
    /// nothing else: the owner's channel ([`with_cancel`](Self::with_cancel))
    /// is untouched, and so is every other round.  The handle may be called
    /// from any thread, before or during the round; a round latched before it
    /// starts ends at its first request.
    fn canceller(&self) -> Option<Canceller> {
        debug_assert!(
            ROUNDS.with(|rounds| rounds.borrow().open.is_empty()),
            "a round is already open on this thread — a wrapper handed `canceller` on \
             without `end_round`, or rounds nest"
        );
        let (cancel, latched) = ROUNDS.with(|rounds| {
            let mut rounds = rounds.borrow_mut();
            let cancel = Cancel::new();
            rounds.open.push(cancel.clone());
            (cancel, rounds.latched.clone())
        });
        Some(Arc::new(move || {
            cancel.cancel();
            latched.send_replace(());
        }))
    }

    /// Ends the round [`canceller`](Self::canceller) opened last on the
    /// calling thread: its handle reaches no request from here on.
    fn end_round(&self) {
        ROUNDS.with(|rounds| {
            rounds.borrow_mut().open.pop();
        });
    }
}

impl fmt::Debug for HttpTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let started = self.engine.lock().is_ok_and(|engine| engine.is_some());
        formatter
            .debug_struct("HttpTransport")
            .field("endpoint", &self.endpoint)
            .field("api_key", &"<REDACTED>")
            .field("timeout", &self.timeout)
            .field("retry_total", &self.retry_total)
            .field("cancel", &self.current_cancel())
            .field(
                "sleeper",
                &if self.sleeper.is_some() {
                    "custom"
                } else {
                    "default"
                },
            )
            .field("started", &started)
            .finish()
    }
}

/// `sag2.py:768`, `:772-773`: strip every trailing slash, then append `/systemone`
/// unless the endpoint already ends in `/decisions` or `/systemone`.
pub(crate) fn normalize_endpoint(endpoint: &str) -> String {
    let endpoint = endpoint.trim_end_matches('/');
    if endpoint.ends_with("/decisions") || endpoint.ends_with("/systemone") {
        endpoint.to_owned()
    } else {
        format!("{endpoint}/systemone")
    }
}

/// Follows redirects as the reference session does (`allow_redirects=True`,
/// `max_redirects=10`), keeping the last status for the error.
fn redirect_policy() -> Policy {
    Policy::custom(|attempt: Attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            let status = attempt.status();
            attempt.error(RedirectsExhausted(status))
        } else {
            attempt.follow()
        }
    })
}

/// What a request that failed is: a connection failure or timeout, or the
/// fatal end of a request that ran out of redirects.
fn outcome(error: &reqwest::Error) -> Result<Failure, JudgeError> {
    if error.is_redirect() {
        // aiohttp raises `TooManyRedirects` there, which the loop does not
        // catch: the request ends for good.
        let status = std::error::Error::source(error)
            .and_then(|source| source.downcast_ref::<RedirectsExhausted>())
            .map(|exhausted| exhausted.0.as_u16())
            .unwrap_or_default();
        return Err(JudgeError::Fatal {
            reason: FatalReason::Status { status },
        });
    }
    Ok(Failure::of(error))
}

/// Whether the response's `Content-Type` lets `response.json()` read the
/// body, as aiohttp 3.14 decides it (`client_reqrep.py:90,250-255`): in lower
/// case, `application/json` or `application/<subtype>+json`, parameters
/// allowed.
fn is_json(content_type: Option<&HeaderValue>) -> bool {
    let Some(content_type) = content_type.and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let content_type = content_type.to_ascii_lowercase();
    let Some(rest) = content_type.strip_prefix("application/") else {
        return false;
    };
    let subtype_byte = |byte: u8| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte);
    rest.starts_with("json")
        || rest.match_indices('+').any(|(plus, _)| {
            plus > 0
                && rest[..plus].bytes().all(subtype_byte)
                && rest[plus + 1..].starts_with("json")
        })
}

/// The `Retry-After` header in its two forms: that many seconds, or an
/// HTTP-date read as the time left until then.  Reported, never obeyed.
fn retry_after(header: Option<&HeaderValue>) -> Option<Duration> {
    let header = header?.to_str().ok()?.trim();
    if let Ok(seconds) = header.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(header).ok()?;
    Some(date.duration_since(SystemTime::now()).unwrap_or_default())
}

/// `min(30, 2 ** min(attempt - 1, 5))` seconds after the attempt that just
/// failed (`sag2.py:809`).
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << attempt.saturating_sub(1).min(5)).min(LONGEST_DELAY)
}

/// A `Counter` increment (`sag2.py:793,805`): the key keeps the position of
/// its first count.
fn count(failures: &mut Object, key: &str) {
    let so_far = match failures.get(key) {
        Some(Value::Int(so_far)) => so_far + 1,
        _ => 1,
    };
    failures.insert(key, Value::Int(so_far));
}

/// `sag2.py:804-808`: a connection failure or timeout is counted, spends a
/// limited retry, and ends the request with itself once the budget is spent.
fn transport_failure(
    failures: &mut Object,
    failure: Failure,
    attempt: u32,
    limited_retries: &mut u32,
) -> Result<(), JudgeError> {
    count(failures, failure.counted_as());
    if *limited_retries == LIMITED_RETRIES {
        return Err(JudgeError::Transport {
            kind: failure.kind(),
            attempt,
        });
    }
    *limited_retries += 1;
    Ok(())
}

/// The reading of a response's body ended early (`sag2.py:794`, `:799`).  A
/// timeout is the reference's `TimeoutError`, which `sag2.py:804` catches
/// wherever it fires.  Anything else is aiohttp's `ClientPayloadError`, which
/// `:804` does not catch: the request ends with this attempt, counted nowhere
/// and not delayed.
fn body_ended(
    failures: &mut Object,
    failure: Failure,
    attempt: u32,
    limited_retries: &mut u32,
) -> Result<(), JudgeError> {
    match failure {
        Failure::Timeout => transport_failure(failures, failure, attempt, limited_retries),
        Failure::Connection => Err(JudgeError::Transport {
            kind: TransportKind::Connection,
            attempt,
        }),
    }
}

/// The body with every occurrence of the API key replaced, as the reference's
/// journal does (`model_api.py:70`).
fn redact(body: &[u8], api_key: &str) -> Vec<u8> {
    let key = api_key.as_bytes();
    if key.is_empty() {
        return body.to_vec();
    }
    let mut redacted = Vec::with_capacity(body.len());
    let mut rest = body;
    while let Some(at) = rest.windows(key.len()).position(|window| window == key) {
        redacted.extend_from_slice(&rest[..at]);
        redacted.extend_from_slice(REDACTED);
        rest = &rest[at + key.len()..];
    }
    redacted.extend_from_slice(rest);
    redacted
}

/// The default sleeper's wait: the delay, or the latch of the owner's channel
/// or of a round open on this thread.
async fn sleep_or_cancel(
    delay: Duration,
    cancel: &Cancel,
    round: &mut watch::Receiver<()>,
) -> Result<(), JudgeError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(JudgeError::Cancelled),
        _ = round_cancelled(round) => Err(JudgeError::Cancelled),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}
