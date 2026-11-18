//! Measurement primitives: wall-clock timers, sample summaries, resident
//! memory, and the on-disk size of an index directory.
//!
//! Every number here is reported, never asserted: wall-clock time on a shared
//! machine is not a test oracle (plan invariant 3).  The deterministic counts a
//! build reports (documents, chunks, frequency keys) come from the index, not
//! from this module.

use std::fs;
use std::path::Path;
use std::time::Instant;

/// A wall-clock timer.
pub struct Timer {
    start: Instant,
}

impl Timer {
    /// Start a timer.
    pub fn start() -> Timer {
        Timer {
            start: Instant::now(),
        }
    }

    /// Milliseconds elapsed since [`Timer::start`].
    pub fn elapsed_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }
}

/// The shape of a sample: count, extremes, median and mean.
#[derive(Debug, Clone, Copy)]
pub struct Summary {
    /// Number of samples.
    pub n: usize,
    /// Smallest sample.
    pub min: f64,
    /// Median sample.
    pub median: f64,
    /// Largest sample.
    pub max: f64,
    /// Arithmetic mean.
    pub mean: f64,
}

impl Summary {
    /// Summarise `values`; an empty slice leaves every field at zero.
    pub fn new(mut values: Vec<f64>) -> Summary {
        let n = values.len();
        if n == 0 {
            return Summary {
                n: 0,
                min: 0.0,
                median: 0.0,
                max: 0.0,
                mean: 0.0,
            };
        }
        values.sort_by(f64::total_cmp);
        let middle = n / 2;
        let median = if n % 2 == 0 {
            (values[middle - 1] + values[middle]) / 2.0
        } else {
            values[middle]
        };
        let mean = values.iter().sum::<f64>() / n as f64;
        Summary {
            n,
            min: values[0],
            median,
            max: values[n - 1],
            mean,
        }
    }
}

/// The high-water mark of this process's resident set, in KiB (`VmHWM`).
///
/// `None` off Linux, where `/proc/self/status` does not exist.
pub fn peak_rss_kib() -> Option<u64> {
    status_kib("VmHWM:")
}

/// This process's current resident set, in KiB (`VmRSS`), for before/after
/// deltas.  `None` off Linux.
pub fn read_rss_kib() -> Option<u64> {
    status_kib("VmRSS:")
}

fn status_kib(key: &str) -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

/// Total byte length of every regular file below `path`, recursively.
///
/// Symlinks are neither followed nor counted, so a loop cannot make this
/// diverge.  A missing or unreadable `path` contributes zero.
pub fn dir_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let entry_path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&entry_path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            total += dir_bytes(&entry_path);
        } else {
            total += metadata.len();
        }
    }
    total
}
