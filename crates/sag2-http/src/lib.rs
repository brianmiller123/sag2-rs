//! HTTP transport for the SAG2 judge.
//!
//! [`HttpTransport`] posts a judge [`sag2::Payload`] to a JEV endpoint with the
//! retry loop of the reference's `JevClient.request` (`sag2.py:782-815`): a
//! 499 is retried without limit and only counted; 408, 429, 500, 502, 503, 504
//! and connection failures share a budget of three limited retries; the delay
//! after the attempt that failed is `min(30, 2^min(attempt - 1, 5))` seconds;
//! any other status, or a response whose body is cut off, ends the request
//! for good.  One request is also bounded by a total retry budget (ten
//! minutes by default, [`HttpTransport::with_retry_total`]): past it no
//! attempt starts and the request ends with [`sag2::JudgeError::Deadline`].  A
//! [`Cancel`] channel stops the loop, in flight or in a delay, and
//! [`HttpTransport::request_observed`] reports every attempt to the caller.
//!
//! Adding a variant to [`ConfigError`] or a field to [`AttemptRecord`] is not
//! a breaking change.
//!
//! `request` blocks on a tokio runtime the transport owns.  Call it from a
//! plain thread or a blocking task, never from an async context: tokio refuses
//! `block_on` there, and a runtime that resolved a host name also refuses to
//! be dropped there.  `sag2`'s `async` feature already runs `search` on
//! `spawn_blocking`.
//!
//! [`RequestJournal`] keeps what every attempt and every successful response
//! of a judge request looked like, under the digest of that request, as the
//! reference's journal does, and [`ReplayTransport`] answers from such a
//! journal without sending anything.  The committed `golden/journal` Gate C
//! replays is not a provider's record directory: the exporter generates it
//! for the payloads the gate recorded and answers them with the reference
//! tests' `OracleJev`, so every answer replayed from it is oracle-derived.
//! [`JudgeConfig`] reads the `JEV_*` variables the reference's benchmark
//! reads.

#![deny(missing_docs)]

mod cancel;
mod config;
mod decode;
mod journal;
mod transport;

pub use cancel::Cancel;
pub use config::JudgeConfig;
pub use journal::{JournalRecord, JournalSummary, ReplayTransport, RequestJournal, TokenUsage};
pub use transport::{AttemptRecord, ConfigError, HttpTransport, Sleeper};
