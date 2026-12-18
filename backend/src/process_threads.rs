//! CPU use of every thread in the Strom process, by thread name, plus the
//! process total.
//!
//! `ThreadStats` only covers GStreamer streaming threads that registered
//! through the thread registry. This sampler looks at the whole process, so
//! the tokio runtime, the HTTP server and library threads show up too. A
//! thread that is also in the registry is labelled with its element, flow and
//! block.
//!
//! Sampling happens on the request path and is cheap: one small `/proc` read
//! per thread, at most once per [`MIN_WINDOW`]. A request inside that window
//! gets the previous report back. No background thread runs while nobody asks.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
use std::collections::HashMap;

#[cfg(target_os = "linux")]
use strom_types::ProcessThreadCpu;
use strom_types::ProcessThreadStats;

use crate::thread_registry::ThreadRegistry;

/// Shortest window a report is averaged over. A request that comes sooner than
/// this after the last sample is answered with the last report.
pub const MIN_WINDOW: Duration = Duration::from_secs(1);

/// Cumulative CPU time of one thread at one moment, in clock ticks.
#[cfg(target_os = "linux")]
struct ThreadReading {
    tid: u64,
    name: String,
    ticks: u64,
}

/// Cumulative CPU times of the process and its threads at one moment.
#[cfg(target_os = "linux")]
struct Reading {
    /// Sum over all cores from /proc/stat (the denominator, as in `ThreadCpuSampler`)
    total_ticks: u64,
    /// utime + stime of the whole process, including threads that have exited
    process_ticks: u64,
    threads: Vec<ThreadReading>,
}

/// What the next sample is measured against.
struct Baseline {
    at: Instant,
    #[cfg(target_os = "linux")]
    reading: Reading,
}

/// Samples the CPU use of the process and of each of its threads.
pub struct ProcessThreadSampler {
    baseline: Option<Baseline>,
    last: Option<ProcessThreadStats>,
    #[cfg(target_os = "linux")]
    num_cpus: usize,
    /// Non-Linux platforms take the process total from sysinfo, which keeps its
    /// own previous reading.
    #[cfg(not(target_os = "linux"))]
    system: sysinfo::System,
}

impl ProcessThreadSampler {
    pub fn new() -> Self {
        Self {
            baseline: None,
            last: None,
            #[cfg(target_os = "linux")]
            num_cpus: crate::system_monitor::get_num_cpus(),
            #[cfg(not(target_os = "linux"))]
            system: sysinfo::System::new(),
        }
    }

    /// Take a sample if the last one is at least [`MIN_WINDOW`] old.
    ///
    /// Returns the report for the window since the last sample, or the previous
    /// report when the last sample is too recent. Returns `None` when there is
    /// no report yet: the first call only takes the baseline, and the caller
    /// waits [`MIN_WINDOW`] and calls again.
    pub fn refresh(&mut self, registry: &ThreadRegistry) -> Option<ProcessThreadStats> {
        let now = Instant::now();
        if let Some(base) = &self.baseline {
            if now.duration_since(base.at) < MIN_WINDOW {
                return self.last.clone();
            }
        }

        let report = self.sample(now, registry);
        if report.is_some() {
            self.last = report.clone();
        }
        report
    }

    #[cfg(target_os = "linux")]
    fn sample(&mut self, now: Instant, registry: &ThreadRegistry) -> Option<ProcessThreadStats> {
        let reading = read_process()?;
        let previous = self.baseline.replace(Baseline { at: now, reading });
        let previous = previous?;
        // Re-borrow the reading just stored, so it is not cloned.
        let current = &self.baseline.as_ref()?.reading;

        let delta_total = current
            .total_ticks
            .saturating_sub(previous.reading.total_ticks);
        let num_cpus = self.num_cpus;

        let previous_ticks: HashMap<u64, u64> = previous
            .reading
            .threads
            .iter()
            .map(|t| (t.tid, t.ticks))
            .collect();
        let registered: HashMap<u64, crate::thread_registry::ThreadInfo> = registry
            .get_all()
            .into_iter()
            .map(|t| (t.thread_id(), t))
            .collect();

        let mut threads = Vec::with_capacity(current.threads.len());
        for t in &current.threads {
            // A thread that started inside the window has no baseline.
            let cpu_usage = match previous_ticks.get(&t.tid) {
                Some(prev) => crate::system_monitor::cpu_usage_percent(
                    t.ticks.saturating_sub(*prev),
                    delta_total,
                    num_cpus,
                ),
                None => 0.0,
            };
            let info = registered.get(&t.tid);
            threads.push(ProcessThreadCpu {
                thread_id: t.tid,
                name: t.name.clone(),
                cpu_usage,
                element_name: info.map(|i| i.element_name.clone()),
                flow_id: info.map(|i| i.flow_id),
                block_id: info.and_then(|i| i.block_id.clone()),
            });
        }
        threads.sort_by(|a, b| {
            b.cpu_usage
                .total_cmp(&a.cpu_usage)
                .then(a.thread_id.cmp(&b.thread_id))
        });

        // The process figure includes threads that exited inside the window.
        // Reads are not atomic, so never report less than what is listed.
        let listed: f32 = threads.iter().map(|t| t.cpu_usage).sum();
        let process_cpu_usage = crate::system_monitor::cpu_usage_percent(
            current
                .process_ticks
                .saturating_sub(previous.reading.process_ticks),
            delta_total,
            num_cpus,
        )
        .max(listed);

        Some(ProcessThreadStats {
            process_cpu_usage,
            per_thread_available: true,
            threads,
            window_ms: now.duration_since(previous.at).as_millis() as u64,
            timestamp: unix_millis(),
        })
    }

    /// Per-thread numbers are not built on this platform: the process total
    /// comes from sysinfo and `per_thread_available` says so.
    #[cfg(not(target_os = "linux"))]
    fn sample(&mut self, now: Instant, _registry: &ThreadRegistry) -> Option<ProcessThreadStats> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate};

        let pid = sysinfo::get_current_pid().ok()?;
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing().with_cpu(),
        );
        let process_cpu_usage = self.system.process(pid).map(|p| p.cpu_usage())?;

        // sysinfo needs two refreshes to report a rate: the first call only primes it.
        let previous = self.baseline.replace(Baseline { at: now })?;
        Some(ProcessThreadStats {
            process_cpu_usage,
            per_thread_available: false,
            threads: Vec::new(),
            window_ms: now.duration_since(previous.at).as_millis() as u64,
            timestamp: unix_millis(),
        })
    }
}

impl Default for ProcessThreadSampler {
    fn default() -> Self {
        Self::new()
    }
}

fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Read the process and every thread from /proc.
#[cfg(target_os = "linux")]
fn read_process() -> Option<Reading> {
    let mut threads = Vec::new();
    for entry in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
        let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        // A thread can exit between the listing and the read: skip it.
        let Ok(content) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some((name, ticks)) = parse_stat(&content) {
            threads.push(ThreadReading { tid, name, ticks });
        }
    }

    let (_, process_ticks) = parse_stat(&std::fs::read_to_string("/proc/self/stat").ok()?)?;
    Some(Reading {
        total_ticks: crate::system_monitor::ThreadCpuSampler::read_total_cpu_time(),
        process_ticks,
        threads,
    })
}

/// Parse `/proc/.../stat` into the thread name and utime + stime in clock ticks.
///
/// The name is in parentheses and can itself contain spaces and parentheses,
/// so the fields after it are found from the last closing parenthesis, as in
/// `ThreadCpuSampler`. The kernel truncates the name to 15 characters.
#[cfg(target_os = "linux")]
fn parse_stat(content: &str) -> Option<(String, u64)> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    let name = content.get(open + 1..close)?.to_string();
    // After (comm): state ppid pgrp session tty_nr tpgid flags minflt cminflt
    // majflt cmajflt utime stime
    let mut fields = content.get(close + 1..)?.split_whitespace().skip(11);
    let utime = fields.next()?.parse::<u64>().ok()?;
    let stime = fields.next()?.parse::<u64>().ok()?;
    Some((name, utime + stime))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn parse_stat_reads_name_and_cpu_ticks() {
        let line = "1234 (tokio-rt-worker) S 1 1234 1234 0 -1 4194560 100 0 0 0 70 30 0 0 20 0 8 0";
        assert_eq!(parse_stat(line), Some(("tokio-rt-worker".to_string(), 100)));
    }

    #[test]
    fn parse_stat_handles_parentheses_and_spaces_in_the_name() {
        let line = "7 (a (b) c) R 1 7 7 0 -1 0 0 0 0 0 5 6 0 0 20 0 1 0";
        assert_eq!(parse_stat(line), Some(("a (b) c".to_string(), 11)));
    }
}
