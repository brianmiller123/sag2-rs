//! Measurement primitives: wall-clock timers, sample summaries, resident
//! memory, and the on-disk size of an index directory.
//!
//! Every number here is reported, never asserted: wall-clock time on a shared
//! machine is not a test oracle (plan invariant 3).  The deterministic counts a
//! build reports (documents, chunks, frequency keys, index bytes) come from the
//! index, not from this module.
//!
//! Resident memory is read from `/proc/self/status` and split into two honest
//! columns: the absolute peak ([`peak_rss_kib`], `VmHWM`) and how much that
//! peak grew during the repeat.  `VmHWM` never decreases, so after the warmup
//! a repeat that allocates no new high-water mark reports a growth of `0`; the
//! absolute peak is the number to compare across repeats.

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
    /// Summarise `values`, or `None` when there is nothing to summarise.
    ///
    /// An empty sample has no min, median, max or mean; reporting zeros for it
    /// would state that a 0 ms build was measured.
    pub fn new(mut values: Vec<f64>) -> Option<Summary> {
        let n = values.len();
        if n == 0 {
            return None;
        }
        values.sort_by(f64::total_cmp);
        let middle = n / 2;
        let median = if n.is_multiple_of(2) {
            (values[middle - 1] + values[middle]) / 2.0
        } else {
            values[middle]
        };
        let mean = values.iter().sum::<f64>() / n as f64;
        Some(Summary {
            n,
            min: values[0],
            median,
            max: values[n - 1],
            mean,
        })
    }
}

/// The high-water mark of this process's resident set, in KiB (`VmHWM`).
///
/// `VmHWM` is monotonic for the process lifetime, so this is an absolute peak,
/// not a per-repeat figure, and reading it before and after a repeat yields a
/// growth that legitimately collapses to `0` once the peak has been reached.
/// `None` off Linux, where `/proc/self/status` does not exist.
pub fn peak_rss_kib() -> Option<u64> {
    status_kib("VmHWM:")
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

#[cfg(test)]
mod tests {
    use super::Summary;

    fn median(values: &[f64]) -> f64 {
        Summary::new(values.to_vec())
            .expect("a non-empty sample has a summary")
            .median
    }

    #[test]
    fn empty_sample_has_no_summary() {
        assert!(Summary::new(Vec::new()).is_none());
    }

    #[test]
    fn even_count_median_averages_the_middle_pair() {
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), 2.5);
        assert_eq!(median(&[1.0, 2.0]), 1.5);
    }

    #[test]
    fn odd_count_median_is_the_middle_sample_after_sorting() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), 2.0);
    }

    #[test]
    fn summary_reports_count_extremes_and_mean() {
        let summary = Summary::new(vec![4.0, 1.0, 3.0, 2.0]).expect("summary");
        assert_eq!(summary.n, 4);
        assert_eq!(summary.min, 1.0);
        assert_eq!(summary.max, 4.0);
        assert_eq!(summary.median, 2.5);
        assert_eq!(summary.mean, 2.5);
    }
}
