//! HTTP transport for the SAG2 judge.
//!
//! [`HttpTransport`] posts a judge [`sag2::Payload`] to a JEV endpoint with the
//! retry loop of the reference's `JevClient.request` (`sag2.py:782-815`): a
//! 499 is retried without limit and only counted; 408, 429, 500, 502, 503, 504
//! and connection failures share a budget of three limited retries; the delay
//! after the attempt that failed is `min(30, 2^min(attempt - 1, 5))` seconds;
//! any other status, or a response whose body is cut off, ends the request
//! for good.  A [`Cancel`] channel stops the loop, in flight or in a delay,
//! and [`HttpTransport::request_observed`] reports every attempt to the caller.
//!
//! Adding a variant to [`ConfigError`] or a field to [`AttemptRecord`] is not
//! a breaking change.
//!
//! `request` blocks on a tokio runtime the transport owns.  Call it from a
//! plain thread or a blocking task, never from an async context: tokio refuses
//! `block_on` there, and a runtime that resolved a host name also refuses to
//! be dropped there.  `sag2`'s `async` feature already runs `search` on
//! `spawn_blocking`.

#![deny(missing_docs)]

mod cancel;
mod decode;
mod transport;

pub use cancel::Cancel;
pub use transport::{AttemptRecord, ConfigError, HttpTransport, Sleeper};
