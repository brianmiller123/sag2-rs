//! The logger the binaries install, so the `log` records the libraries emit
//! reach the operator; the reference prints them at `WARNING`
//! (`run_sag2_benchmark.py:643`).
//!
//! One line per record on stderr — `<level> <module path>: <message>` — and
//! nothing else: no timestamps, no colours.  Errors and warnings print by
//! default; `SAG2_LOG` names another maximum for the whole run.

use std::io::{self, Write};
use std::sync::Mutex;

use log::{LevelFilter, Log, Metadata, Record};

/// The environment variable naming the maximum level of a run: one of
/// `off | error | warn | info | debug | trace`, case-insensitive.
const LEVEL_VARIABLE: &str = "SAG2_LOG";

/// The maximum level without an override: errors and warnings.
const DEFAULT_FILTER: LevelFilter = LevelFilter::Warn;

/// Install the logger for this process: one line per record on stderr, at the
/// maximum level `SAG2_LOG` names, or at errors and warnings when the variable
/// is unset, empty or not one of `off | error | warn | info | debug | trace`
/// (case-insensitive) — a typo never stops a command.  A line is
/// `<level> <module path>: <message>`.
///
/// Call it once, before any library code runs: a record emitted before the
/// call is discarded.  A logger that is already installed stays: the call
/// neither panics nor changes its level.
pub fn init_logging() {
    let filter = filter_from(std::env::var(LEVEL_VARIABLE).ok().as_deref());
    install(filter, Box::new(io::stderr()));
}

/// The maximum level a run prints: the name the value spells, or
/// [`DEFAULT_FILTER`] when there is no value, it is empty or no name matches.
fn filter_from(value: Option<&str>) -> LevelFilter {
    value
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_FILTER)
}

/// Install a logger with `filter` over `sink` and publish the level.  A logger
/// that is already installed is left alone, level included.
fn install(filter: LevelFilter, sink: Box<dyn Write + Send>) {
    if log::set_boxed_logger(Box::new(Logger {
        filter,
        sink: Mutex::new(sink),
    }))
    .is_ok()
    {
        log::set_max_level(filter);
    }
}

/// Writes every record at or below `filter` to `sink` as one line.
struct Logger<W: Write> {
    filter: LevelFilter,
    sink: Mutex<W>,
}

impl<W: Write + Send> Log for Logger<W> {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.filter
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = writeln!(
            sink,
            "{} {}: {}",
            record.level(),
            record.target(),
            record.args()
        );
    }

    fn flush(&self) {
        let mut sink = self
            .sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = sink.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Level;

    /// A logger over an in-memory sink.
    fn logger(filter: LevelFilter) -> Logger<Vec<u8>> {
        Logger {
            filter,
            sink: Mutex::new(Vec::new()),
        }
    }

    fn metadata(level: Level) -> Metadata<'static> {
        Metadata::builder()
            .level(level)
            .target("sag2::judge")
            .build()
    }

    /// Whether a logger with `filter` enables a record at `level`.
    fn enabled(filter: LevelFilter, level: Level) -> bool {
        logger(filter).enabled(&metadata(level))
    }

    /// The line a logger with `filter` writes for a record at `level`.
    fn line(filter: LevelFilter, level: Level) -> String {
        let logger = logger(filter);
        logger.log(
            &Record::builder()
                .level(level)
                .target("sag2::judge")
                .args(format_args!("spent the budget; see journal"))
                .build(),
        );
        let bytes = logger.sink.into_inner().expect("the sink is not poisoned");
        String::from_utf8(bytes).expect("the line is UTF-8")
    }

    #[test]
    fn a_level_name_selects_its_level_in_any_case() {
        let levels = [
            ("off", LevelFilter::Off),
            ("error", LevelFilter::Error),
            ("warn", LevelFilter::Warn),
            ("info", LevelFilter::Info),
            ("debug", LevelFilter::Debug),
            ("trace", LevelFilter::Trace),
        ];
        for (name, level) in levels {
            assert_eq!(filter_from(Some(name)), level, "{name}");
            assert_eq!(filter_from(Some(&name.to_uppercase())), level, "{name}");
        }
    }

    #[test]
    fn a_missing_empty_or_unknown_value_keeps_the_default() {
        assert_eq!(filter_from(None), LevelFilter::Warn);
        assert_eq!(filter_from(Some("")), LevelFilter::Warn);
        assert_eq!(filter_from(Some("verbose")), LevelFilter::Warn);
        assert_eq!(filter_from(Some("warning")), LevelFilter::Warn);
    }

    #[test]
    fn errors_and_warnings_are_enabled_by_default_and_nothing_below() {
        assert!(enabled(DEFAULT_FILTER, Level::Error));
        assert!(enabled(DEFAULT_FILTER, Level::Warn));
        assert!(!enabled(DEFAULT_FILTER, Level::Info));
        assert!(!enabled(DEFAULT_FILTER, Level::Debug));
        assert!(!enabled(DEFAULT_FILTER, Level::Trace));
    }

    #[test]
    fn an_override_enables_exactly_its_level_and_below() {
        assert!(!enabled(LevelFilter::Off, Level::Error));
        assert!(enabled(LevelFilter::Info, Level::Warn));
        assert!(enabled(LevelFilter::Info, Level::Info));
        assert!(!enabled(LevelFilter::Info, Level::Debug));
        assert!(enabled(LevelFilter::Trace, Level::Trace));
    }

    #[test]
    fn a_record_is_one_line_naming_its_level_and_module_path() {
        assert_eq!(
            line(LevelFilter::Warn, Level::Warn),
            "WARN sag2::judge: spent the budget; see journal\n"
        );
        assert_eq!(
            line(LevelFilter::Error, Level::Error),
            "ERROR sag2::judge: spent the budget; see journal\n"
        );
    }

    #[test]
    fn a_disabled_record_writes_nothing() {
        assert_eq!(line(LevelFilter::Warn, Level::Info), "");
        assert_eq!(line(LevelFilter::Off, Level::Error), "");
    }

    #[test]
    fn install_publishes_the_level_and_a_later_install_changes_nothing() {
        // The process logger can be installed once; this is the only test in
        // this process that installs it (the re-exec child below installs its
        // own, in a process of its own).
        install(LevelFilter::Debug, Box::new(Vec::<u8>::new()));
        assert_eq!(log::max_level(), LevelFilter::Debug);
        assert!(log::logger().enabled(&metadata(Level::Debug)));
        assert!(!log::logger().enabled(&metadata(Level::Trace)));

        install(LevelFilter::Off, Box::new(Vec::<u8>::new()));
        assert_eq!(log::max_level(), LevelFilter::Debug);
        assert!(log::logger().enabled(&metadata(Level::Debug)));
    }

    /// Set in the child of
    /// [`init_logging_installs_a_logger_that_prints_to_stderr`](init_logging_installs_a_logger_that_prints_to_stderr);
    /// without it the child test is a no-op.
    const CHILD: &str = "SAG2_LOG_TEST_CHILD";

    /// The child of the test below: with [`CHILD`] set, it installs the
    /// logger as a binary does and emits one record per level.
    #[test]
    fn the_child_installs_the_logger_and_emits() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        init_logging();
        log::info!("an information record");
        log::debug!("a debug record");
        log::trace!("a trace record");
    }

    /// `init_logging`'s own statements, run by a child test process with
    /// `SAG2_LOG=debug`: its stderr carries the information and the debug
    /// record in the installed format, and nothing at trace.
    #[test]
    fn init_logging_installs_a_logger_that_prints_to_stderr() {
        let output = std::process::Command::new(std::env::current_exe().expect("the test binary"))
            .args([
                "--exact",
                "logging::tests::the_child_installs_the_logger_and_emits",
            ])
            .env("SAG2_LOG", "debug")
            .env(CHILD, "1")
            .output()
            .expect("the child test process runs");
        let stderr = String::from_utf8(output.stderr).expect("the child's stderr is UTF-8");

        assert!(output.status.success(), "{stderr}");
        assert!(
            stderr.contains("INFO sag2::logging::tests: an information record\n"),
            "{stderr}"
        );
        assert!(
            stderr.contains("DEBUG sag2::logging::tests: a debug record\n"),
            "{stderr}"
        );
        assert!(!stderr.contains("TRACE"), "{stderr}");
    }
}
