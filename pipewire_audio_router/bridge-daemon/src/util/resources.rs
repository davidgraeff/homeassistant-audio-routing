//! The daemon watching its own open files and threads.
//!
//! A leak in this process does not fail one thing: once the open-file limit is reached,
//! `accept` fails and the API stops answering while audio limps on. On 2026-12-08 that
//! took ~20 hours of an AirPlay session leak to happen and nothing said so beforehand.
//! A high limit would only have moved the outage further out; what helps is noticing
//! the growth. So the limit is moderate ([`OPEN_FILE_LIMIT`]) and the daemon samples
//! its own counts once a minute and warns — in the log and in `/api/status` — when:
//!
//! * more than half the open-file limit is in use, or
//! * the **lowest** count of the last [`WINDOW`] sits well above the lowest count of
//!   the first [`WARMUP`] after start. A minimum, because a leak raises the floor while
//!   normal peaks (a speaker connecting, a burst of requests) do not.

use serde::Serialize;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The soft limit on open files the daemon runs with. The container starts it at 1024,
/// which a busy router (every speaker, AirPlay session, PipeWire stream and HTTP
/// connection holds some) can reach in normal use; this leaves room for that while a
/// leak still reaches the warning threshold in hours rather than never.
pub(crate) const OPEN_FILE_LIMIT: u64 = 4096;
/// How often the counts are sampled.
const SAMPLE_EVERY: Duration = Duration::from_secs(60);
/// After start: the time over which the baseline (the lowest count) is taken. Speakers
/// connect, sessions open and caches fill in the first minutes.
const WARMUP: Duration = Duration::from_secs(30 * 60);
/// The window whose lowest count is compared with the baseline.
const WINDOW: Duration = Duration::from_secs(30 * 60);

/// One reading, `at_secs` after start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sample {
    pub(crate) at_secs: u64,
    pub(crate) open_files: u64,
    pub(crate) threads: u64,
}

/// What `/api/status` reports.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct ResourceStatus {
    /// Open file descriptors right now.
    pub(crate) open_files: Option<u64>,
    /// The soft limit on open files.
    pub(crate) open_files_limit: Option<u64>,
    /// Threads right now.
    pub(crate) threads: Option<u64>,
    /// The lowest counts in the first 30 minutes after start; absent until then.
    pub(crate) baseline_open_files: Option<u64>,
    pub(crate) baseline_threads: Option<u64>,
    /// Sentences for a person; empty when all is well.
    pub(crate) warnings: Vec<String>,
}

/// The growth over the baseline that counts as a leak: at least `abs`, and at least half
/// the baseline.
fn leak_margin(baseline: u64, abs: u64) -> u64 {
    abs.max(baseline / 2)
}

/// The warnings for one reading. Pure, so every threshold is testable.
///
/// `baseline` is `(open_files, threads)`; `window_min` the lowest counts of the last
/// [`WINDOW`], `None` until a whole window after the warm-up has been seen.
pub(crate) fn evaluate(latest: Sample, limit: Option<u64>, baseline: Option<(u64, u64)>, window_min: Option<(u64, u64)>) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(limit) = limit {
        if limit > 0 && latest.open_files * 2 >= limit {
            warnings.push(format!(
                "{} of {} open files in use — more than half the limit; at the limit the API stops answering",
                latest.open_files, limit
            ));
        }
    }
    if let (Some((base_fds, base_threads)), Some((min_fds, min_threads))) = (baseline, window_min) {
        if min_fds >= base_fds + leak_margin(base_fds, 100) {
            warnings
                .push(format!("open files have not dropped below {min_fds} for 30 min (lowest after start: {base_fds}) — likely a leak"));
        }
        if min_threads >= base_threads + leak_margin(base_threads, 30) {
            warnings.push(format!(
                "threads have not dropped below {min_threads} for 30 min (lowest after start: {base_threads}) — likely a leak"
            ));
        }
    }
    warnings
}

/// The sampled history: the warm-up minimum, then a sliding window.
#[derive(Default)]
struct Watch {
    warmup_min: Option<(u64, u64)>,
    baseline: Option<(u64, u64)>,
    window: VecDeque<Sample>,
    limit: Option<u64>,
    warnings: Vec<String>,
}

impl Watch {
    /// Take one reading; returns the warnings that are new and those that cleared.
    fn observe(&mut self, s: Sample, limit: Option<u64>) -> (Vec<String>, bool) {
        self.limit = limit;
        let counts = (s.open_files, s.threads);
        if s.at_secs < WARMUP.as_secs() {
            self.warmup_min = Some(match self.warmup_min {
                Some((f, t)) => (f.min(counts.0), t.min(counts.1)),
                None => counts,
            });
        } else if self.baseline.is_none() {
            self.baseline = Some(self.warmup_min.unwrap_or(counts));
        }
        self.window.push_back(s);
        while self.window.front().is_some_and(|old| old.at_secs + WINDOW.as_secs() < s.at_secs) {
            self.window.pop_front();
        }
        // A full window, all of it after the warm-up.
        let full = s.at_secs >= (WARMUP + WINDOW).as_secs();
        let window_min = full.then(|| {
            let fds = self.window.iter().map(|x| x.open_files).min().unwrap_or(s.open_files);
            let threads = self.window.iter().map(|x| x.threads).min().unwrap_or(s.threads);
            (fds, threads)
        });
        let warnings = evaluate(s, limit, self.baseline, window_min);
        let new: Vec<String> = warnings.iter().filter(|w| !self.warnings.contains(w)).cloned().collect();
        let cleared = !self.warnings.is_empty() && warnings.is_empty();
        self.warnings = warnings;
        (new, cleared)
    }
}

fn watch() -> &'static Mutex<Watch> {
    static WATCH: OnceLock<Mutex<Watch>> = OnceLock::new();
    WATCH.get_or_init(|| Mutex::new(Watch::default()))
}

fn started() -> Instant {
    static STARTED: OnceLock<Instant> = OnceLock::new();
    *STARTED.get_or_init(Instant::now)
}

/// Open file descriptors of this process, or `None` where `/proc` is not readable.
fn open_files() -> Option<u64> {
    std::fs::read_dir("/proc/self/fd").ok().map(|d| d.count() as u64)
}

/// Threads of this process, from `/proc/self/status`.
fn threads() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|l| l.strip_prefix("Threads:")).and_then(|v| v.trim().parse().ok())
}

/// The soft limit on open files.
fn open_file_limit() -> Option<u64> {
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit only writes the struct passed to it.
    (unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0).then_some(lim.rlim_cur)
}

/// Raise the soft limit on open files to [`OPEN_FILE_LIMIT`] (or the hard limit, if
/// lower). Never lowers a limit that is already higher.
pub(crate) fn set_open_file_limit() {
    started();
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit/setrlimit only read and write the struct passed to them.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            return;
        }
        let target = OPEN_FILE_LIMIT.min(lim.rlim_max);
        if lim.rlim_cur >= target {
            return;
        }
        let before = lim.rlim_cur;
        lim.rlim_cur = target;
        if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) == 0 {
            tracing::info!("open file limit raised from {before} to {target}");
        } else {
            tracing::warn!("could not raise the open file limit from {before}: {}", std::io::Error::last_os_error());
        }
    }
}

/// Sample once a minute for the life of the process. Call from inside the runtime.
pub(crate) fn spawn() {
    tokio::spawn(async {
        let mut tick = tokio::time::interval(SAMPLE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let (Some(open_files), Some(threads)) = (open_files(), threads()) else {
                continue; // no /proc: nothing to watch
            };
            let sample = Sample { at_secs: started().elapsed().as_secs(), open_files, threads };
            let (new, cleared) = watch().lock().unwrap_or_else(|p| p.into_inner()).observe(sample, open_file_limit());
            for w in new {
                tracing::warn!("resources: {w}");
            }
            if cleared {
                tracing::info!("resources: back to normal ({open_files} open files, {threads} threads)");
            }
        }
    });
}

/// The counts right now, with the baseline and warnings of the last sample.
pub(crate) fn status() -> ResourceStatus {
    let w = watch().lock().unwrap_or_else(|p| p.into_inner());
    ResourceStatus {
        open_files: open_files(),
        open_files_limit: open_file_limit().or(w.limit),
        threads: threads(),
        baseline_open_files: w.baseline.map(|b| b.0),
        baseline_threads: w.baseline.map(|b| b.1),
        warnings: w.warnings.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60;

    fn s(at_min: u64, open_files: u64, threads: u64) -> Sample {
        Sample { at_secs: at_min * MIN, open_files, threads }
    }

    #[test]
    fn more_than_half_the_limit_is_a_warning_on_its_own() {
        assert!(evaluate(s(1, 2047, 50), Some(4096), None, None).is_empty());
        let w = evaluate(s(1, 2048, 50), Some(4096), None, None);
        assert_eq!(w.len(), 1);
        assert!(w[0].starts_with("2048 of 4096 open files"), "{w:?}");
    }

    #[test]
    fn a_leak_like_the_airplay_one_is_reported_within_hours_and_peaks_are_not() {
        let mut watch = Watch::default();
        // Warm-up: settles at 240 fds / 55 threads, with a start-up peak.
        for m in 0..30 {
            let peak = if m == 2 { 200 } else { 0 };
            assert_eq!(watch.observe(s(m, 240 + peak, 55), Some(4096)).0, vec![] as Vec<String>);
        }
        assert_eq!(watch.baseline, None);
        // Normal life: a brief burst of 150 fds and 40 threads is not a leak.
        for m in 30..120 {
            let burst = if m == 70 { (150, 40) } else { (0, 0) };
            let (new, _) = watch.observe(s(m, 250 + burst.0, 57 + burst.1), Some(4096));
            assert!(new.is_empty(), "minute {m}: {new:?}");
        }
        assert_eq!(watch.baseline, Some((240, 55)));
        // The 2026-12-08 leak: one session every 10 min leaving 2 threads and ~3 fds.
        let mut first_warning = None;
        for m in 120..600 {
            let leaked = (m - 120) / 10;
            let (new, _) = watch.observe(s(m, 250 + 3 * leaked, 57 + 2 * leaked), Some(4096));
            if !new.is_empty() && first_warning.is_none() {
                first_warning = Some((m, new));
            }
        }
        let (at, w) = first_warning.expect("the leak is reported");
        assert!(w[0].starts_with("threads have not dropped below"), "{w:?}");
        assert!(at - 120 <= 4 * 60, "reported {} min into the leak", at - 120);
    }

    #[test]
    fn a_cleared_warning_is_reported_as_cleared() {
        let mut watch = Watch::default();
        assert!(!watch.observe(s(1, 3000, 50), Some(4096)).0.is_empty());
        let (new, cleared) = watch.observe(s(2, 300, 50), Some(4096));
        assert!(new.is_empty());
        assert!(cleared);
        assert!(watch.warnings.is_empty());
    }

    #[test]
    fn the_counts_of_this_process_can_be_read() {
        assert!(open_files().is_some_and(|n| n > 0));
        assert!(threads().is_some_and(|n| n > 0));
        assert!(open_file_limit().is_some_and(|n| n > 0));
    }
}
