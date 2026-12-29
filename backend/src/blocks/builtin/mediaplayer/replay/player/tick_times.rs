//! For the log: which step of a slow output tick took the time (#1865).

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
    /// Handing what is done with to the release thread.
    pub hand_over: Duration,
}

/// The steps of one output tick, from its clock wait on.
pub(super) struct TickTimes {
    started: Instant,
    last: Instant,
    /// The group's time, the source switch and the frame.
    pub cursor: Duration,
    /// A lane was committed on this tick (part of `cursor`), with this many
    /// pictures handed to the release thread.
    pub commit: Option<usize>,
    pub audio: Duration,
    pub picture: PictureTimes,
    /// New caps, if any, and the push.
    pub push: Duration,
}

impl TickTimes {
    pub(super) fn start() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last: now,
            cursor: Duration::ZERO,
            commit: None,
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
        info!(
            "Replay {}: a slow output tick of {} ms: cursor {} ms{}, audio {} ms, read ahead {} ms, \
             transitions {} ms, render {} ms, hand-over {} ms, push {} ms",
            block_id,
            total.as_millis(),
            self.cursor.as_millis(),
            commit,
            self.audio.as_millis(),
            self.picture.read_ahead.as_millis(),
            self.picture.shaper.as_millis(),
            self.picture.render.as_millis(),
            self.picture.hand_over.as_millis(),
            self.push.as_millis()
        );
    }
}
