//! What a player holds, said in one log line when it goes idle, when it has
//! freed its window after playback ended (see `ended`) and when its output
//! stops (#1939): decoded pictures per live lane, pictures held for
//! transitions, batches waiting on the release thread, GL pipelines, open
//! decoders, what their pools gave the frame store uncopied, what the pools of
//! closed decoders still hold (#2117), and the CUDA contexts the decoders made
//! (#2116). Idle is no video transition and no request for one held: a clip
//! may still be playing, cued or paused, and the decoded window is kept. It is
//! also said after an idle decode worker has closed its decoder (see
//! `idle_close`).
//!
//! The stored pictures, the pool buffers and the spare ones, of the open pools
//! and of the closed ones, are also read on demand, for the group's
//! diagnostics (#2117, [`Stored::figures`]).

use super::*;
use crate::blocks::builtin::mediaplayer::replay::cuda_contexts::CudaContexts;
use crate::blocks::builtin::mediaplayer::replay::decode::{
    closed_pools, picture_address, pool_and_spare, ClosedPools, WorkerPool,
};
use crate::blocks::builtin::mediaplayer::replay::timeline::PictureFigures;
use crate::blocks::builtin::mediaplayer::replay::video_gl::GlList;
use std::sync::atomic::AtomicUsize;

/// How long a player is idle before the line, so that what a transition
/// leaves has been freed.
pub(super) const SETTLE: Duration = Duration::from_secs(1);

/// Where a player's pictures are, and its decoders' pools. It can be read
/// apart from the player, and keeps no picture and no GStreamer object alive.
#[derive(Default)]
pub(super) struct Stored {
    /// Every lane made, while something holds it.
    lanes: Mutex<Vec<Weak<Lane>>>,
    /// The frame stores of old lanes that wait to be freed.
    waiting: Mutex<Vec<Weak<Mutex<FrameStore>>>>,
    /// Each decode worker's decoder pool.
    worker_pools: [WorkerPool; DECODE_WORKERS],
}

impl Stored {
    fn live_lanes(&self) -> Vec<Arc<Lane>> {
        lock(&self.lanes).iter().filter_map(Weak::upgrade).collect()
    }

    /// How many pictures the lanes store, and the addresses of all pictures
    /// the player holds. A lane's lock is held only to copy its pictures'
    /// addresses.
    fn held(&self) -> (usize, HashSet<usize>) {
        let mut held = Vec::new();
        for lane in self.live_lanes() {
            let decoded = lock(&lane.decoded);
            held.extend(decoded.frames.values().map(|b| picture_address(b)));
        }
        let pictures = held.len();
        // After the lanes: a store is listed here before it leaves its lane.
        let waiting: Vec<_> = lock(&self.waiting)
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for store in waiting {
            held.extend(lock(&store).frames.values().map(|b| picture_address(b)));
        }
        (pictures, held.into_iter().collect())
    }

    /// The pictures the lanes store, the buffers in the decode workers'
    /// pools, and those of them that hold no picture of the player, for the
    /// open pools and for the closed ones. The pictures read for transitions
    /// come from decoders of their own, so none is in these pools.
    pub(super) fn figures(&self) -> PictureFigures {
        self.figures_and_closed().0
    }

    /// [`Stored::figures`], and what it counted of the closed pools.
    fn figures_and_closed(&self) -> (PictureFigures, ClosedPools) {
        let (pictures, held) = self.held();
        let (pool_buffers, spare_buffers) = pool_and_spare(&self.worker_pools, &held);
        let closed = closed_pools(&self.worker_pools, &held);
        let figures = PictureFigures {
            pictures: pictures as u64,
            pool_buffers: pool_buffers as u64,
            spare_buffers: spare_buffers as u64,
            closed_pool_buffers: closed.buffers as u64,
            closed_spare_buffers: closed.spare as u64,
            closed_pool_bytes: closed.bytes,
        };
        (figures, closed)
    }

    /// The spare buffers of one decode worker's `pool`.
    pub(super) fn spare_in(&self, pool: &WorkerPool) -> usize {
        let (_, held) = self.held();
        pool_and_spare(std::slice::from_ref(pool), &held).1
    }
}

/// An old lane's frame store on its way to the release thread, counted in the
/// decoded budget until freed.
pub(super) struct Parked {
    pub(super) store: Arc<Mutex<FrameStore>>,
    pub(super) _counted: release::Counted,
}

impl Drop for Parked {
    fn drop(&mut self) {
        // Taken, so that it is freed outside the lock, and before the count.
        let store = std::mem::take(&mut *lock(&self.store));
        drop(store);
    }
}

/// What a player keeps count of for the line.
#[derive(Default)]
pub(super) struct Holding {
    /// Read by the diagnostics too.
    pub(super) stored: Arc<Stored>,
    /// Set by the output tick: a video transition, or a request for one, is
    /// held.
    pub(super) busy: AtomicBool,
    /// The times a transition's read waited for room in the decoded budget.
    pub(super) budget_waits: std::sync::atomic::AtomicU64,
    /// Batches the release thread has not freed yet.
    pub(super) release_waiting: Arc<AtomicUsize>,
    /// The GL blenders and fitters alive.
    pub(super) gl: GlList,
    /// Decoders the decode workers have open.
    pub(super) worker_decoders: Arc<AtomicUsize>,
    /// Times an idle decode worker closed its decoder (#2117).
    pub(super) idle_closes: std::sync::atomic::AtomicU64,
    /// Decoders the reads of transition pictures have open.
    pub(super) read_decoders: Arc<AtomicUsize>,
    /// The CUDA contexts the decoders of both kinds made (#2116).
    pub(super) cuda_contexts: CudaContexts,
}

impl Holding {
    pub(super) fn note_lane(&self, lane: &Arc<Lane>) {
        let mut lanes = lock(&self.stored.lanes);
        lanes.retain(|l| l.strong_count() > 0);
        lanes.push(Arc::downgrade(lane));
    }

    /// Count the pictures of `store` as held while it waits to be freed.
    pub(super) fn note_waiting(&self, store: &Arc<Mutex<FrameStore>>) {
        let mut waiting = lock(&self.stored.waiting);
        waiting.retain(|s| s.strong_count() > 0);
        waiting.push(Arc::downgrade(store));
    }

    /// The pool count of decode worker `w`.
    pub(super) fn worker_pool(&self, w: usize) -> WorkerPool {
        self.stored.worker_pools.get(w).cloned().unwrap_or_default()
    }
}

/// One open decoder in a count, until dropped.
pub(super) struct OpenDecoder(Arc<AtomicUsize>);

impl OpenDecoder {
    pub(super) fn new(count: &Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(count))
    }
}

impl Drop for OpenDecoder {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Finds the moment to log: once each time the player has been idle for
/// [`SETTLE`].
#[derive(Default)]
pub(super) struct IdleEdge {
    since: Option<Instant>,
    said: bool,
}

impl IdleEdge {
    pub(super) fn due(&mut self, busy: bool, now: Instant) -> bool {
        if busy {
            *self = Self::default();
            return false;
        }
        let since = *self.since.get_or_insert(now);
        let due = !self.said && now.saturating_duration_since(since) >= SETTLE;
        self.said |= due;
        due
    }
}

impl ReplayPlayer {
    /// Log what the player holds. `when` says at what moment.
    pub(super) fn log_holding(&self, when: &str) {
        let (current, pending) = self.lanes();
        let lanes = self.holding.stored.live_lanes();
        let (mut pictures, mut picture_bytes) = (0usize, 0u64);
        let per_lane: Vec<String> = lanes
            .iter()
            .map(|lane| {
                let role = if Arc::ptr_eq(lane, &current) {
                    "current"
                } else if pending.as_ref().is_some_and(|p| Arc::ptr_eq(lane, p)) {
                    "pending"
                } else {
                    "other"
                };
                let (n, bytes) = {
                    let decoded = lock(&lane.decoded);
                    let bytes: u64 = decoded.frames.values().map(|b| b.size() as u64).sum();
                    (decoded.frames.len(), bytes)
                };
                pictures += n;
                picture_bytes += bytes;
                format!("{} {}/{}", role, n, bytes)
            })
            .collect();
        let gl = self.holding.gl.lines();
        let (mut pool_buffers, mut pool_bytes) = (0usize, 0u64);
        let per_worker: Vec<String> = self
            .holding
            .stored
            .worker_pools
            .iter()
            .enumerate()
            .map(|(w, pool)| {
                let (n, bytes) = pool.figures();
                pool_buffers += n;
                pool_bytes += bytes;
                format!("{} {}/{}", w, n, bytes)
            })
            .collect();
        let (figures, closed) = self.holding.stored.figures_and_closed();
        info!(
            "Replay {}: held ({}): lanes={} pictures={} picture_bytes={} per_lane=[{}] \
             transition_bytes={} decoded_budget={} budget_waits={} release_waiting={} gl={} gl_list=[{}] worker_decoders={} \
             idle_closes={} pool_buffers={} spare_buffers={} pool_bytes={} per_worker_pool=[{}] \
             closed_pools={} closed_pool_buffers={} closed_spare_buffers={} closed_pool_bytes={} \
             read_decoders={} {}",
            self.block_id,
            when,
            lanes.len(),
            pictures,
            picture_bytes,
            per_lane.join(", "),
            self.transition_bytes.load(Ordering::Relaxed),
            self.decoded_budget(),
            self.holding.budget_waits.load(Ordering::Relaxed),
            self.holding.release_waiting.load(Ordering::Relaxed),
            gl.len(),
            gl.join("; "),
            self.holding.worker_decoders.load(Ordering::Relaxed),
            self.holding.idle_closes.load(Ordering::Relaxed),
            pool_buffers,
            figures.spare_buffers,
            pool_bytes,
            per_worker.join(", "),
            closed.pools,
            closed.buffers,
            closed.spare,
            closed.bytes,
            self.holding.read_decoders.load(Ordering::Relaxed),
            self.holding.cuda_contexts.figures()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_is_said_once_after_it_has_settled() {
        let t0 = Instant::now();
        let mut edge = IdleEdge::default();
        assert!(!edge.due(false, t0));
        assert!(!edge.due(false, t0 + SETTLE / 2));
        assert!(edge.due(false, t0 + SETTLE));
        assert!(!edge.due(false, t0 + SETTLE * 3));
        // Busy, then idle again: it settles anew, and is said again.
        assert!(!edge.due(true, t0 + SETTLE * 4));
        assert!(!edge.due(false, t0 + SETTLE * 5));
        assert!(edge.due(false, t0 + SETTLE * 6));
    }
}
