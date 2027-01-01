//! For the log: which step of a slow output tick took the time (#1865).

use super::super::lock_waits::{self, Waits};
use std::time::{Duration, Instant};
use tracing::info;

/// Between two reports of a tick that is slow but too short to be seen.
const QUIET: Duration = Duration::from_secs(1);

/// The steps of the transition or fade of one tick.
#[derive(Clone, Copy, Default)]
pub(super) struct PictureTimes {
    /// Asking for the pictures ahead, and planning with them.
    pub read_ahead: Duration,
    /// Following the transitions, also ending them.
    pub shaper: Duration,
    /// Fitting and blending.
    pub render: Duration,
    /// Of `render`: fitting.
    pub fit: Duration,
    /// Of `render`: blending.
    pub blend: Duration,
    /// Of `render`: making a GL fitter or blender on this tick.
    pub gl_setup: Duration,
    /// This was the first rendered tick of a transition or fade.
    pub first_tick: bool,
    /// Handing what is done with to the release thread.
    pub hand_over: Duration,
}

/// The parts of the `cursor` step, in order.
#[derive(Clone, Copy, Default)]
pub(super) struct CursorSteps {
    /// The group's time at this tick.
    pub timeline: Duration,
    /// Settling a source switch.
    pub switch: Duration,
    /// Finding the decoded picture of the time.
    pub pick: Duration,
    /// The picture held in a hole, and what is noted of the tick.
    pub held: Duration,
    /// Checking and counting the picture.
    pub checks: Duration,
    /// Keeping it, which lets the one before go.
    pub last_picture: Duration,
    /// Its layout.
    pub caps: Duration,
    /// Watching for a standstill.
    pub stall: Duration,
}

/// What the system counted for one thread.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct ThreadUsage {
    cpu: Duration,
    voluntary: libc::c_long,
    involuntary: libc::c_long,
}

#[cfg(target_os = "linux")]
impl ThreadUsage {
    /// Of the calling thread.
    fn now() -> Option<Self> {
        // SAFETY: getrusage fills the struct it is given; all zeros is a
        // valid value of it.
        let usage = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            if libc::getrusage(libc::RUSAGE_THREAD, &mut usage) != 0 {
                return None;
            }
            usage
        };
        let time = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
        };
        Some(Self {
            cpu: time(usage.ru_utime) + time(usage.ru_stime),
            voluntary: usage.ru_nvcsw,
            involuntary: usage.ru_nivcsw,
        })
    }
}

/// The steps of one output tick, from its clock wait on.
pub(super) struct TickTimes {
    started: Instant,
    last: Instant,
    /// The group's time, the source switch and the frame.
    pub cursor: Duration,
    /// The parts of `cursor`.
    pub steps: CursorSteps,
    /// The waits for locks during `cursor`.
    waits: Waits,
    /// The thread's figures at the start of the tick.
    #[cfg(target_os = "linux")]
    usage: Option<ThreadUsage>,
    /// A lane was committed on this tick (part of `cursor`), with this many
    /// pictures handed to the release thread.
    pub commit: Option<usize>,
    /// Shown pictures replaced on this tick and handed to the release thread.
    pub handed_over: usize,
    pub audio: Duration,
    pub picture: PictureTimes,
    /// New caps, if any, and the push.
    pub push: Duration,
}

impl TickTimes {
    pub(super) fn start() -> Self {
        // What was counted before this tick is not its own.
        lock_waits::take();
        let now = Instant::now();
        Self {
            started: now,
            last: now,
            cursor: Duration::ZERO,
            steps: CursorSteps::default(),
            waits: Waits::default(),
            #[cfg(target_os = "linux")]
            usage: ThreadUsage::now(),
            commit: None,
            handed_over: 0,
            audio: Duration::ZERO,
            picture: PictureTimes::default(),
            push: Duration::ZERO,
        }
    }

    /// The time since the lap before, or the start.
    pub(super) fn lap(&mut self) -> Duration {
        let now = Instant::now();
        let took = now - self.last;
        self.last = now;
        took
    }

    /// The `cursor` step ends here, with its last part.
    pub(super) fn end_cursor(&mut self) {
        self.steps.stall = self.lap();
        self.cursor = self.last - self.started;
        self.waits = lock_waits::take();
    }

    /// The thread's CPU time and context switches since the start of the
    /// tick: voluntary ones are waits it made itself, involuntary ones the
    /// times the system took the CPU from it.
    #[cfg(target_os = "linux")]
    fn thread_figures(&self) -> String {
        match self.usage.zip(ThreadUsage::now()) {
            Some((from, to)) => format!(
                "thread CPU {} ms, {} voluntary context switches, \
                 {} involuntary context switches",
                to.cpu.saturating_sub(from.cpu).as_millis(),
                to.voluntary - from.voluntary,
                to.involuntary - from.involuntary
            ),
            None => "thread CPU not read".to_string(),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn thread_figures(&self) -> String {
        "thread CPU not measured on this platform".to_string()
    }

    /// Log the steps when the tick took longer than a period of `period_ns`.
    /// One too short to be seen is logged at most once in [`QUIET`].
    pub(super) fn report(&self, block_id: &str, period_ns: f64, logged: &mut Option<Instant>) {
        let total = self.started.elapsed();
        if total.as_nanos() as f64 <= period_ns {
            return;
        }
        let seen = total.as_nanos() >= super::stall::SEEN_NS as u128;
        if !seen && logged.is_some_and(|at| at.elapsed() < QUIET) {
            return;
        }
        *logged = Some(Instant::now());
        let commit = self.commit.map_or_else(String::new, |pictures| {
            format!(" (commit, {pictures} pictures handed over)")
        });
        let steps = &self.steps;
        let waits = &self.waits;
        info!(
            "Replay {}: a slow output tick of {} ms: cursor {} ms{}, audio {} ms, read ahead {} ms, \
             transitions {} ms, render {} ms (fit {} ms, blend {} ms, GL setup {} ms, \
             first tick of a transition: {}), hand-over {} ms, push {} ms; in cursor: \
             timeline {} ms, switch {} ms, pick {} ms, held {} ms, checks {} ms, \
             last picture {} ms ({} handed over), caps {} ms, stall {} ms; lock waits: lanes {} ms, \
             decoded {} ms, anchor {} ms, queue {} ms; {}",
            block_id,
            total.as_millis(),
            self.cursor.as_millis(),
            commit,
            self.audio.as_millis(),
            self.picture.read_ahead.as_millis(),
            self.picture.shaper.as_millis(),
            self.picture.render.as_millis(),
            self.picture.fit.as_millis(),
            self.picture.blend.as_millis(),
            self.picture.gl_setup.as_millis(),
            if self.picture.first_tick { "yes" } else { "no" },
            self.picture.hand_over.as_millis(),
            self.push.as_millis(),
            steps.timeline.as_millis(),
            steps.switch.as_millis(),
            steps.pick.as_millis(),
            steps.held.as_millis(),
            steps.checks.as_millis(),
            steps.last_picture.as_millis(),
            self.handed_over,
            steps.caps.as_millis(),
            steps.stall.as_millis(),
            waits.lanes.as_millis(),
            waits.decoded.as_millis(),
            waits.anchor.as_millis(),
            waits.queue.as_millis(),
            self.thread_figures()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::lock_waits::Waited;
    use super::*;
    use std::sync::{mpsc, Arc, Mutex};

    /// What the subscriber of one test writes.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_slow_tick_names_the_lock_it_waited_for() {
        let held = Arc::new(Mutex::new(()));
        let (locked, is_locked) = mpsc::channel();
        let holder = std::thread::spawn({
            let held = Arc::clone(&held);
            move || {
                let _guard = held.lock().unwrap();
                locked.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(400));
            }
        });
        is_locked.recv_timeout(Duration::from_secs(10)).unwrap();
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let mut times = TickTimes::start();
            drop(lock_waits::lock(Waited::Decoded, &held));
            times.steps.pick = times.lap();
            times.end_cursor();
            times.handed_over = 1;
            times.picture.fit = Duration::from_millis(2);
            times.picture.blend = Duration::from_millis(3);
            times.picture.gl_setup = Duration::from_millis(4);
            times.picture.first_tick = true;
            assert!(
                times.waits.decoded >= Duration::from_millis(100),
                "{:?}",
                times.waits.decoded
            );
            assert!(times.cursor >= times.steps.pick);
            times.report("unit", 40e6, &mut None);
        });
        holder.join().unwrap();
        let line = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        for part in [
            "a slow output tick",
            "in cursor: timeline ",
            "lock waits: lanes 0 ms",
            "(fit 2 ms, blend 3 ms, GL setup 4 ms, first tick of a transition: yes)",
            " ms (1 handed over), caps ",
        ] {
            assert!(line.contains(part), "{part}: {line}");
        }
        #[cfg(target_os = "linux")]
        {
            assert!(line.contains("involuntary context switches"), "{line}");
            // The wait for the lock above gave up the CPU at least once.
            let (before, _) = line
                .split_once(" voluntary context switches")
                .unwrap_or_else(|| panic!("no voluntary context switches: {line}"));
            let count: u64 = before
                .rsplit(' ')
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or_else(|| panic!("no count: {line}"));
            assert!(count >= 1, "{line}");
        }
    }
}
