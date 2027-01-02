//! A decode worker with no job closes its decoder when the decoder's pool
//! holds many spare buffers (#2117). The stored pictures stay, and the next
//! job opens a new decoder. Closing the decoder does not by itself free its
//! pool's buffers: a `GstBufferPool` frees nothing while one of them is out,
//! as one that holds a stored picture is (see `docs/UPSTREAM_NOTES.md`). The
//! diagnostics count what closed pools still hold. The closed decoder is freed
//! on the release thread, as at the end of playback (see `ended`). Playback
//! players and exports run the same workers.

use super::holding::OpenDecoder;
use super::*;

/// How long a worker has no job before its spare buffers are counted. In play
/// at 1x with the default 2 s segments and two workers taking turns, a worker
/// has a job about every 4 s, and every 20 s at 0.2x. A longer gap costs at
/// most one new decoder for it.
pub(crate) const IDLE_DELAY: Duration = Duration::from_secs(20);

/// The spare buffers an idle worker's pool may keep: with two workers, at
/// most 50 a player, the target of #2117.
pub(crate) const SPARE_BOUND: usize = 25;

/// When an idle worker closes its decoder.
#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) delay: Duration,
    /// `None`, set by tests only: any idle worker is over the bound.
    pub(crate) bound: Option<usize>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            delay: IDLE_DELAY,
            bound: Some(SPARE_BOUND),
        }
    }
}

/// One worker's stretch without a job. A job starts a new one.
#[derive(Default)]
pub(crate) struct IdleClose {
    since: Option<Instant>,
    /// The spare buffers have been counted in this stretch.
    counted: bool,
    /// The decoder was closed in this stretch, and the line after it is still
    /// to be logged.
    to_say: bool,
}

impl IdleClose {
    /// Whether to close the decoder now. `spare` counts the spare buffers of
    /// the worker's pool: it is asked once a stretch, after the delay.
    pub(crate) fn due(
        &mut self,
        now: Instant,
        limits: Limits,
        spare: impl FnOnce() -> usize,
    ) -> bool {
        let since = *self.since.get_or_insert(now);
        if self.counted || now.saturating_duration_since(since) < limits.delay {
            return false;
        }
        self.counted = true;
        let spare = spare();
        limits.bound.is_none_or(|bound| spare > bound)
    }
}

/// Limits a test sets for the players of one block id.
#[cfg(test)]
pub(crate) mod test_limits {
    use super::Limits;
    use std::sync::Mutex;

    static SET: Mutex<Vec<(String, Limits)>> = Mutex::new(Vec::new());

    /// The limits hold until this is dropped.
    pub(crate) struct Set(String);

    impl Drop for Set {
        fn drop(&mut self) {
            super::super::lock(&SET).retain(|(id, _)| *id != self.0);
        }
    }

    pub(crate) fn set(block_id: &str, limits: Limits) -> Set {
        super::super::lock(&SET).push((block_id.to_string(), limits));
        Set(block_id.to_string())
    }

    pub(super) fn of(block_id: &str) -> Option<Limits> {
        let set = super::super::lock(&SET);
        set.iter().find(|(id, _)| id == block_id).map(|(_, l)| *l)
    }
}

impl ReplayPlayer {
    fn idle_limits(&self) -> Limits {
        #[cfg(test)]
        if let Some(limits) = test_limits::of(&self.block_id) {
            return limits;
        }
        Limits::default()
    }

    /// Called by a decode worker that found no job: `pool` counts its
    /// decoder's buffers.
    pub(super) fn close_if_idle(
        &self,
        idle: &mut IdleClose,
        pool: &WorkerPool,
        decoder: &mut SegmentDecoder,
        open: &mut Option<OpenDecoder>,
    ) {
        // Say what is held once the decoder has been freed.
        if idle.to_say && self.holding.release_waiting.load(Ordering::Relaxed) == 0 {
            idle.to_say = false;
            self.log_holding("idle close");
        }
        if !decoder.is_open() {
            return;
        }
        let mut spare = 0;
        let due = idle.due(Instant::now(), self.idle_limits(), || {
            spare = self.holding.stored.spare_in(pool);
            spare
        });
        if due && self.close_decoder(decoder, open) {
            idle.to_say = true;
            self.holding.idle_closes.fetch_add(1, Ordering::Relaxed);
            info!(
                "Replay {}: closed an idle decoder with {} spare buffers in its pool",
                self.block_id, spare
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_worker_closes_only_past_the_delay_and_over_the_bound() {
        let limits = Limits::default();
        let t0 = Instant::now();
        let over = || SPARE_BOUND + 1;

        let mut idle = IdleClose::default();
        assert!(!idle.due(t0, limits, over), "a stretch just begun");
        assert!(!idle.due(t0 + IDLE_DELAY / 2, limits, over), "too soon");
        assert!(idle.due(t0 + IDLE_DELAY, limits, over));

        // At the bound the decoder stays, and the buffers are not counted
        // again in the same stretch.
        let mut idle = IdleClose::default();
        assert!(!idle.due(t0, limits, over));
        assert!(!idle.due(t0 + IDLE_DELAY, limits, || SPARE_BOUND));
        assert!(!idle.due(t0 + IDLE_DELAY * 2, limits, || panic!("counted again")));

        // A job starts a new stretch: the delay runs again.
        let mut idle = IdleClose::default();
        assert!(!idle.due(t0, limits, over));
        idle = IdleClose::default();
        assert!(!idle.due(t0 + IDLE_DELAY, limits, over), "idle time kept");
        assert!(idle.due(t0 + IDLE_DELAY * 2, limits, over));
    }
}
