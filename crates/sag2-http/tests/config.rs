//! `JudgeConfig`: the lookups, the env file, the precedence and the redacted
//! `Debug`.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use common::Scratch;
use sag2_http::{ConfigError, JudgeConfig};

/// Set only in the child process `run_in` starts.
const CHILD: &str = "SAG2_HTTP_TEST_CHILD";
/// The env file under test, in that child's environment.
const FILE: &str = "SAG2_HTTP_TEST_FILE";
const TIMEOUT: Duration = Duration::from_secs(7);

const BASE_URL: (&str, &str) = ("JEV_BASE_URL", "http://127.0.0.1:1/");
const MODEL: (&str, &str) = ("JEV_MODEL", "jev-1");
const KEY: (&str, &str) = ("JEV_API_KEY", "jev-key");
const OPENROUTER: (&str, &str) = ("OPENROUTER_API_KEY", "openrouter-key");
const ALL: [(&str, &str); 3] = [BASE_URL, MODEL, KEY];

/// Answers `Some` for the names in `values`, `None` for the others.
fn lookup<'a>(values: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |name| {
        values
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_owned())
    }
}

/// Runs the test named `test` of this binary in a child process whose
/// environment is exactly `variables`.  The test's child branch runs there and
/// returns before it comes here.
fn run_in(test: &str, variables: &[(&str, &str)]) {
    let output = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", test])
        .env_clear()
        .env(CHILD, "1")
        .envs(variables.iter().copied())
        .output()
        .expect("the child run");
    assert!(
        output.status.success(),
        "`{test}` in a child process failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Runs the test named `test` in a child process whose environment is exactly
/// `variables`; unlike [`run_in`], a value may be any `OsString`, so a
/// non-UTF-8 one can be set.
#[cfg(unix)]
fn run_in_os(test: &str, variables: &[(&str, std::ffi::OsString)]) {
    let mut command = Command::new(std::env::current_exe().expect("this test binary"));
    command.args(["--exact", test]).env_clear().env(CHILD, "1");
    for (name, value) in variables {
        command.env(name, value);
    }
    let output = command.output().expect("the child run");
    assert!(
        output.status.success(),
        "`{test}` in a child process failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The test's child branch, when this is the child: what it was given.
fn child_file() -> Option<PathBuf> {
    std::env::var_os(CHILD).map(|_| PathBuf::from(std::env::var_os(FILE).expect("the file")))
}

#[test]
fn each_missing_variable_is_named() {
    for (missing, _) in ALL {
        let others: Vec<_> = ALL
            .iter()
            .filter(|(key, _)| *key != missing)
            .copied()
            .collect();
        let error = JudgeConfig::from_lookup(lookup(&others), TIMEOUT)
            .expect_err("one variable is missing");
        assert_eq!(
            error,
            ConfigError::Missing {
                name: (*missing).to_owned()
            }
        );
    }
    let config = JudgeConfig::from_lookup(lookup(&ALL), TIMEOUT).expect("all three");
    assert_eq!(config.endpoint, "http://127.0.0.1:1/");
    assert_eq!(config.model, "jev-1");
    assert_eq!(config.api_key, "jev-key");
    assert_eq!(config.timeout, TIMEOUT);
}

#[test]
fn the_key_is_openrouter_s_then_jev_s_and_an_empty_one_is_missing() {
    // `run_sag2_benchmark.py:541`:
    // `os.getenv("OPENROUTER_API_KEY") or os.getenv("JEV_API_KEY", "")`.
    let both = [BASE_URL, MODEL, KEY, OPENROUTER];
    assert_eq!(
        JudgeConfig::from_lookup(lookup(&both), TIMEOUT)
            .expect("both keys")
            .api_key,
        "openrouter-key"
    );
    let empty = [BASE_URL, MODEL, KEY, ("OPENROUTER_API_KEY", "")];
    assert_eq!(
        JudgeConfig::from_lookup(lookup(&empty), TIMEOUT)
            .expect("an empty OpenRouter key falls through")
            .api_key,
        "jev-key"
    );
    let neither = [
        BASE_URL,
        MODEL,
        ("OPENROUTER_API_KEY", ""),
        ("JEV_API_KEY", ""),
    ];
    assert_eq!(
        JudgeConfig::from_lookup(lookup(&neither), TIMEOUT).expect_err("no key"),
        ConfigError::Missing {
            name: "JEV_API_KEY".to_owned()
        }
    );
    // An empty model is carried on, as the reference carries it.
    let empty_model = [BASE_URL, ("JEV_MODEL", ""), KEY];
    assert_eq!(
        JudgeConfig::from_lookup(lookup(&empty_model), TIMEOUT)
            .expect("the model is there")
            .model,
        ""
    );
}

#[test]
fn debug_prints_the_key_redacted() {
    let config = JudgeConfig::new("http://127.0.0.1:1", "jev-1", "sk-live-secret", TIMEOUT);
    assert_eq!(
        (
            config.endpoint.as_str(),
            config.model.as_str(),
            config.api_key.as_str(),
            config.timeout
        ),
        ("http://127.0.0.1:1", "jev-1", "sk-live-secret", TIMEOUT)
    );

    let printed = format!("{config:?}");

    assert!(printed.contains("<REDACTED>"), "{printed}");
    assert!(!printed.contains("sk-live-secret"), "{printed}");
    assert!(
        printed.contains("jev-1") && printed.contains("http://127.0.0.1:1"),
        "{printed}"
    );
}

#[test]
fn the_transport_and_the_judge_follow_the_config() {
    let config = JudgeConfig::new("http://127.0.0.1:1/", "jev-1", "sk-live-secret", TIMEOUT);
    let transport = config.transport().expect("a usable endpoint");
    let printed = format!("{transport:?}");
    assert!(
        printed.contains("\"http://127.0.0.1:1/systemone\""),
        "the endpoint as the transport posts to it: {printed}"
    );
    assert!(
        printed.contains("<REDACTED>") && !printed.contains("sk-live-secret"),
        "{printed}"
    );
    config.judge().expect("a judge");

    let broken = JudgeConfig::new("not a url", "jev-1", "k", TIMEOUT);
    assert!(matches!(
        broken.transport(),
        Err(ConfigError::InvalidEndpoint { .. })
    ));
    assert!(matches!(
        broken.judge(),
        Err(ConfigError::InvalidEndpoint { .. })
    ));
}

#[test]
fn an_env_file_that_cannot_be_read_is_reported() {
    let scratch = Scratch::new("no-env-file");
    let path = scratch.path().join(".env");

    let error = JudgeConfig::from_env_file(&path, TIMEOUT).expect_err("no file there");

    assert!(
        matches!(
            &error,
            ConfigError::EnvFile { path: reported, .. }
                if reported == &path.display().to_string()
        ),
        "{error:?}"
    );
}

#[test]
fn an_env_file_is_read_as_key_value_lines_with_optional_quotes() {
    if let Some(path) = child_file() {
        let config = JudgeConfig::from_env_file(&path, TIMEOUT).expect("the file has all three");
        assert_eq!(config.endpoint, "https://openrouter.ai/api/alpha/decisions");
        assert_eq!(config.model, "typesafe/jev-1.13");
        assert_eq!(config.api_key, "quoted key = kept");
        assert_eq!(config.timeout, TIMEOUT);
        // The environment has none of them: the file is all there is.
        assert_eq!(
            JudgeConfig::from_env(TIMEOUT).expect_err("nothing in the environment"),
            ConfigError::Missing {
                name: "JEV_BASE_URL".to_owned()
            }
        );
        return;
    }
    let scratch = Scratch::new("env-file");
    let path = scratch.path().join(".env");
    std::fs::write(
        &path,
        "# the reference's .env shape\n\
         OPENROUTER_API_KEY=\n\
         \n\
         JEV_BASE_URL=https://openrouter.ai/api/alpha/decisions\n\
           JEV_MODEL =  'typesafe/jev-1.13'  \n\
         JEV_API_KEY=\"quoted key = kept\"\n\
         BARE=unquoted value\n\
         UNMATCHED=\"kept\n\
         EMPTY=\n\
         not a key value line\n",
    )
    .expect("the env file");
    run_in(
        "an_env_file_is_read_as_key_value_lines_with_optional_quotes",
        &[(FILE, &path.display().to_string())],
    );
}

#[test]
fn the_environment_wins_over_the_env_file() {
    if let Some(path) = child_file() {
        let config = JudgeConfig::from_env_file(&path, TIMEOUT).expect("file and environment");
        assert_eq!(config.model, "from-env");
        assert_eq!(config.endpoint, "http://127.0.0.1:9/");
        // The environment's `JEV_API_KEY` is empty, so the file's
        // `OPENROUTER_API_KEY` is the key (`run_sag2_benchmark.py:541`).
        assert_eq!(config.api_key, "openrouter-from-file");
        return;
    }
    let scratch = Scratch::new("precedence");
    let path = scratch.path().join(".env");
    std::fs::write(
        &path,
        "JEV_MODEL=from-file\n\
         JEV_BASE_URL=http://127.0.0.1:9/\n\
         JEV_API_KEY=from-file\n\
         OPENROUTER_API_KEY=openrouter-from-file\n",
    )
    .expect("the env file");
    run_in(
        "the_environment_wins_over_the_env_file",
        &[
            (FILE, &path.display().to_string()),
            ("JEV_MODEL", "from-env"),
            ("JEV_API_KEY", ""),
        ],
    );
}

#[test]
fn an_empty_variable_in_the_environment_still_wins_over_the_file() {
    // python-dotenv's `load_dotenv` does not override: a variable the
    // environment has, empty or not, is not taken from the file.
    if let Some(path) = child_file() {
        assert_eq!(
            JudgeConfig::from_env_file(&path, TIMEOUT).expect_err("the key stays empty"),
            ConfigError::Missing {
                name: "JEV_API_KEY".to_owned()
            }
        );
        return;
    }
    let scratch = Scratch::new("empty-wins");
    let path = scratch.path().join(".env");
    std::fs::write(
        &path,
        "JEV_BASE_URL=http://127.0.0.1:9/\nJEV_MODEL=jev-1\nJEV_API_KEY=from-file\n",
    )
    .expect("the env file");
    run_in(
        "an_empty_variable_in_the_environment_still_wins_over_the_file",
        &[(FILE, &path.display().to_string()), ("JEV_API_KEY", "")],
    );
}

#[test]
#[cfg(unix)]
fn a_non_utf8_environment_value_is_not_taken_from_the_file() {
    // python-dotenv's `load_dotenv` tests presence, not decodability: the
    // environment's value is never replaced by the file's.
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    if let Some(path) = child_file() {
        assert_eq!(
            JudgeConfig::from_env_file(&path, TIMEOUT)
                .expect_err("the environment's JEV_MODEL cannot be carried as UTF-8"),
            ConfigError::Missing {
                name: "JEV_MODEL".to_owned()
            }
        );
        return;
    }
    let scratch = Scratch::new("non-utf8-env");
    let path = scratch.path().join(".env");
    std::fs::write(
        &path,
        "JEV_BASE_URL=http://127.0.0.1:9/\nJEV_MODEL=from-file\nJEV_API_KEY=from-file\n",
    )
    .expect("the env file");
    run_in_os(
        "a_non_utf8_environment_value_is_not_taken_from_the_file",
        &[
            (FILE, path.display().to_string().into()),
            ("JEV_BASE_URL", "http://127.0.0.1:9/".into()),
            ("JEV_API_KEY", "from-env".into()),
            ("JEV_MODEL", OsString::from_vec(vec![b'x', 0xff, b'y'])),
        ],
    );
}
