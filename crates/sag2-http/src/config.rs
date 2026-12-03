//! The judge's configuration: the `JEV_*` variables, where the reference's
//! benchmark reads them from, and how an env file is read.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use sag2::BatchedJudge;

use crate::transport::{ConfigError, HttpTransport, DEFAULT_RETRY_TOTAL};

/// The judge's endpoint, model and API key as the reference's benchmark reads
/// them (`run_sag2_benchmark.py:536-541`), and the timeout its transport
/// gives each attempt.
///
/// `JEV_BASE_URL` and `JEV_MODEL` are read by name; where the reference falls
/// back to `https://openrouter.ai/api/alpha/decisions` and
/// `typesafe/jev-1.13` (`:537-540`), a missing one is [`ConfigError::Missing`]
/// here: no default is invented.  The API key is `OPENROUTER_API_KEY` when it
/// is not empty, else `JEV_API_KEY` (`:541`), and an empty key counts as
/// absent, as it does there (`:556`).  The endpoint is kept as given;
/// [`HttpTransport::new`] normalises it.
pub struct JudgeConfig {
    /// `JEV_BASE_URL`: the base URL or the complete `/decisions` endpoint.
    pub endpoint: String,
    /// `JEV_MODEL`: the judge model name.
    pub model: String,
    /// The API key; [`Debug`](Self) prints `<REDACTED>` in its place.
    pub api_key: String,
    /// What each attempt of the transport may take.  The reference takes it
    /// from the caller's `ClientTimeout`, so it is always given.
    pub timeout: Duration,
    /// What the whole request, retries and delays together, may take
    /// (SAG-Wiki `retry_total_secs`, ten minutes by default);
    /// [`Self::transport`] applies it.
    pub retry_total: Duration,
}

impl JudgeConfig {
    /// The config stated outright.
    pub fn new(endpoint: &str, model: &str, api_key: &str, timeout: Duration) -> Self {
        Self {
            endpoint: endpoint.to_owned(),
            model: model.to_owned(),
            api_key: api_key.to_owned(),
            timeout,
            retry_total: DEFAULT_RETRY_TOTAL,
        }
    }

    /// Reads the variables through `lookup`, which answers `None` for one it
    /// does not have; that one is [`ConfigError::Missing`] by name.
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
        timeout: Duration,
    ) -> Result<Self, ConfigError> {
        let variable = |name: &str| {
            lookup(name).ok_or_else(|| ConfigError::Missing {
                name: name.to_owned(),
            })
        };
        let non_empty = |name: &str| lookup(name).filter(|value| !value.is_empty());
        Ok(Self {
            endpoint: variable("JEV_BASE_URL")?,
            model: variable("JEV_MODEL")?,
            api_key: non_empty("OPENROUTER_API_KEY")
                .or_else(|| non_empty("JEV_API_KEY"))
                .ok_or(ConfigError::Missing {
                    name: "JEV_API_KEY".to_owned(),
                })?,
            timeout,
            retry_total: DEFAULT_RETRY_TOTAL,
        })
    }

    /// [`Self::from_lookup`] over the process environment.
    pub fn from_env(timeout: Duration) -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok(), timeout)
    }

    /// [`Self::from_lookup`] over the process environment and the env file at
    /// `path`, as `load_dotenv` loads it (`run_sag2_benchmark.py:536`): a
    /// variable the environment has, empty or not, is not taken from the file.
    /// Presence is the variable name, not a decodable value: a non-UTF-8 value
    /// cannot become a `String`, so it reads as missing rather than letting the
    /// file supply the name's value.
    ///
    /// The file holds `KEY=VALUE` lines.  A blank line or one starting with
    /// `#` is skipped; the key and the value are trimmed; a matching pair of
    /// single or double quotes around the value is dropped; nothing is
    /// expanded; a later line wins over an earlier one.  A line without `=` is
    /// skipped with a warning, as python-dotenv skips it.
    pub fn from_env_file(path: &Path, timeout: Duration) -> Result<Self, ConfigError> {
        let file = read_env_file(path)?;
        Self::from_lookup(
            |name| {
                if std::env::var_os(name).is_some() {
                    std::env::var(name).ok()
                } else {
                    file.get(name).cloned()
                }
            },
            timeout,
        )
    }

    /// The transport the config describes, with [`Self::retry_total`].
    pub fn transport(&self) -> Result<HttpTransport, ConfigError> {
        HttpTransport::new(&self.endpoint, &self.api_key, self.timeout)
            .map(|transport| transport.with_retry_total(self.retry_total))
    }

    /// A [`BatchedJudge`] over [`Self::transport`] with the config's model.
    pub fn judge(&self) -> Result<BatchedJudge<HttpTransport>, ConfigError> {
        Ok(BatchedJudge::with_model(self.transport()?, &self.model))
    }
}

impl fmt::Debug for JudgeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JudgeConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &"<REDACTED>")
            .field("timeout", &self.timeout)
            .field("retry_total", &self.retry_total)
            .finish()
    }
}

/// The env file's variables, a later line winning, as in the dict
/// python-dotenv builds from the file.
fn read_env_file(path: &Path) -> Result<HashMap<String, String>, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|error| ConfigError::EnvFile {
        path: path.display().to_string(),
        reason: error.to_string(),
    })?;
    let mut variables = HashMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            log::warn!(
                "the env file {} has no `=` on line {}; skipped",
                path.display(),
                index + 1
            );
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            log::warn!(
                "the env file {} has no name before `=` on line {}; skipped",
                path.display(),
                index + 1
            );
            continue;
        }
        variables.insert(key.to_owned(), unquote(value.trim()).to_owned());
    }
    Ok(variables)
}

/// The value without a matching pair of single or double quotes around it.
fn unquote(value: &str) -> &str {
    let bytes = value.as_bytes();
    let quoted =
        matches!(bytes, [b'"' | b'\'', .., b'"' | b'\''] if bytes[0] == bytes[bytes.len() - 1]);
    match quoted {
        true => &value[1..value.len() - 1],
        false => value,
    }
}
