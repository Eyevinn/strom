//! What a playing player is done with after a video transition (its pictures,
//! a replaced GL blender or fitter) or a clip change (the old lane's decoded
//! pictures) is freed on a thread of its own. Freeing them on the output tick
//! is what a late tick at the end of a transition pointed to: hundreds of
//! pictures in device memory go at once (#1865).
//!
//! What waits here still counts in the player's decoded budget: a read's
//! account is dropped after its pictures, and so is a lane's [`Counted`].

use super::super::decode::PipelineThreads;
use super::{lock, ReplayPlayer};
use std::any::Any;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Something to free. Whatever it is, dropping it does the work.
pub(super) type Retired = Box<dyn Any + Send>;

/// How long the end of a player waits for the thread before leaving it to
/// finish by itself.
const END_DEADLINE: Duration = Duration::from_secs(5);
/// Freeing that takes this long is logged.
const SLOW: Duration = Duration::from_millis(100);

/// Bytes counted in the player's decoded budget until dropped. Put after
/// what holds them, so that it is freed first.
pub(super) struct Counted {
    held: Arc<AtomicU64>,
    bytes: u64,
}

impl Counted {
    pub(super) fn new(held: &Arc<AtomicU64>, bytes: u64) -> Self {
        held.fetch_add(bytes, Ordering::Relaxed);
        Self {
            held: Arc::clone(held),
            bytes,
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl ReplayPlayer {
    /// Hand `batch` to the player's release thread. It is never freed here:
    /// see [`Release::hand_over`].
    pub(super) fn hand_over(&self, batch: Vec<Retired>) {
        lock(&self.releaser).hand_over(
            &self.block_id,
            &self.threads,
            &self.holding.release_waiting,
            batch,
        );
    }

    /// End the release thread, waiting for it with a deadline.
    pub(super) fn end_release(&self) {
        let mut release = std::mem::take(&mut *lock(&self.releaser));
        // What was kept for want of a thread gets one more try.
        if !release.kept.is_empty() {
            release.send_kept(&self.block_id, &self.threads, &self.holding.release_waiting);
        }
        // Outside the lock. The player puts out no more.
        drop(release);
    }
}

/// The release thread of a player, and what waits for one.
#[derive(Default)]
pub(super) struct Release {
    thread: Option<Releaser>,
    /// Batches no thread has taken yet.
    kept: Vec<Vec<Retired>>,
    /// Tests only: no thread can be started.
    #[cfg(test)]
    no_thread: bool,
}

impl Release {
    /// Give `batch` to the release thread, started now if there is none. The
    /// caller is the output tick, so nothing is freed here: without a thread
    /// the batch is kept, and the thread tried again on the next hand-over.
    /// `count` is kept at the number of batches not freed yet.
    fn hand_over(
        &mut self,
        block_id: &str,
        threads: &PipelineThreads,
        count: &Arc<AtomicUsize>,
        batch: Vec<Retired>,
    ) {
        if count.load(Ordering::Relaxed) > 8 {
            return drop(batch);
        }
        count.fetch_add(1, Ordering::Relaxed);
        self.kept.push(batch);
        self.send_kept(block_id, threads, count);
    }

    fn send_kept(&mut self, block_id: &str, threads: &PipelineThreads, count: &Arc<AtomicUsize>) {
        #[cfg(test)]
        let may_start = !self.no_thread;
        #[cfg(not(test))]
        let may_start = true;
        if self.thread.is_none() && may_start {
            match Releaser::new(block_id, threads, count) {
                Ok(r) => self.thread = Some(r),
                Err(e) => warn!("Replay {}: no thread to free pictures: {}", block_id, e),
            }
        }
        let Some(thread) = &self.thread else {
            return;
        };
        let mut gone = false;
        for batch in std::mem::take(&mut self.kept) {
            if let Err(batch) = thread.release(batch) {
                gone = true;
                self.kept.push(batch);
            }
        }
        if gone {
            warn!("Replay {}: the release thread is gone", block_id);
            // Its drop does not wait: the thread has ended.
            self.thread = None;
        }
    }
}

/// The release thread of one player.
pub(super) struct Releaser {
    /// `None` once the thread is told to end. Unbounded: a hand-over is
    /// never refused, the decoded budget bounds what waits.
    work: Option<mpsc::Sender<Vec<Retired>>>,
    /// Disconnected when the thread has ended.
    ended: mpsc::Receiver<()>,
    block_id: String,
}

impl Releaser {
    /// Start the thread, with the settings of the flow `threads` belongs to.
    /// `count` is kept at the number of batches not freed yet.
    fn new(
        block_id: &str,
        threads: &PipelineThreads,
        count: &Arc<AtomicUsize>,
    ) -> std::io::Result<Self> {
        let (work, waiting) = mpsc::channel::<Vec<Retired>>();
        let (ending, ended) = mpsc::channel::<()>();
        let threads = threads.clone();
        let freed = Arc::clone(count);
        let name = format!("replay-release-{}", block_id);
        let id = block_id.to_string();
        std::thread::Builder::new()
            .name(name.clone())
            .spawn(move || {
                // Dropped last: the end of the thread.
                let _ending = ending;
                let _flow = match &threads {
                    PipelineThreads::Block { config, block_id } => {
                        config.enter_block_thread(&name, block_id)
                    }
                    PipelineThreads::Outside => None,
                };
                for batch in waiting {
                    let started = Instant::now();
                    drop(batch);
                    freed.fetch_sub(1, Ordering::Relaxed);
                    let took = started.elapsed();
                    if took >= SLOW {
                        info!(
                            "Replay {}: freeing after a transition took {} ms",
                            id,
                            took.as_millis()
                        );
                    }
                }
            })?;
        Ok(Self {
            work: Some(work),
            ended,
            block_id: block_id.to_string(),
        })
    }

    /// Hand `batch` over without waiting. It comes back when the thread is
    /// gone.
    fn release(&self, batch: Vec<Retired>) -> Result<(), Vec<Retired>> {
        let Some(work) = &self.work else {
            return Err(batch);
        };
        work.send(batch).map_err(|mpsc::SendError(batch)| batch)
    }
}

impl Drop for Releaser {
    fn drop(&mut self) {
        self.work = None;
        if let Err(mpsc::RecvTimeoutError::Timeout) = self.ended.recv_timeout(END_DEADLINE) {
            warn!(
                "Replay {}: still freeing after {:?}, the release thread is left to finish",
                self.block_id, END_DEADLINE
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waits for its gate when it has one, then notes the thread that freed it.
    struct Probe {
        gate: Option<mpsc::Receiver<()>>,
        freed: mpsc::Sender<String>,
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            if let Some(gate) = self.gate.take() {
                let _ = gate.recv_timeout(Duration::from_secs(10));
            }
            let name = std::thread::current().name().unwrap_or("").to_string();
            let _ = self.freed.send(name);
        }
    }

    fn probe(gate: Option<mpsc::Receiver<()>>, freed: &mpsc::Sender<String>) -> Vec<Retired> {
        vec![Box::new(Probe {
            gate,
            freed: freed.clone(),
        })]
    }

    /// Hand `batches` over from a thread named as an output tick.
    fn from_the_tick(release: &mut Release, count: &Arc<AtomicUsize>, batches: Vec<Vec<Retired>>) {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("replay-tick-test".into())
                .spawn_scoped(scope, move || {
                    for batch in batches {
                        release.hand_over("test", &PipelineThreads::Outside, count, batch);
                    }
                })
                .unwrap();
        });
    }

    /// The output tick frees nothing, however far behind the release thread
    /// is (#2096).
    #[test]
    fn a_hand_over_to_a_thread_far_behind_frees_nothing_on_the_tick() {
        let (freed, frees) = mpsc::channel();
        let (open, gate) = mpsc::channel();
        let count = Arc::new(AtomicUsize::new(0));
        let mut release = Release::default();
        // The thread is held in the first; more than a few wait behind it.
        let mut batches = vec![probe(Some(gate), &freed)];
        batches.extend((0..20).map(|_| probe(None, &freed)));
        from_the_tick(&mut release, &count, batches);
        assert_eq!(
            frees.try_iter().count(),
            0,
            "freed while the thread is held"
        );
        open.send(()).unwrap();
        for _ in 0..21 {
            let by = frees
                .recv_timeout(Duration::from_secs(10))
                .expect("not freed");
            assert_eq!(by, "replay-release-test");
        }
        drop(release);
        assert_eq!(count.load(Ordering::Relaxed), 0);
    }

    /// Without a thread the batches are kept, and go to the one started on a
    /// later hand-over.
    #[test]
    fn a_hand_over_with_no_thread_keeps_the_batch() {
        let (freed, frees) = mpsc::channel();
        let count = Arc::new(AtomicUsize::new(0));
        let mut release = Release {
            no_thread: true,
            ..Default::default()
        };
        from_the_tick(&mut release, &count, vec![probe(None, &freed)]);
        assert_eq!(frees.try_iter().count(), 0, "freed with no thread");
        assert_eq!(count.load(Ordering::Relaxed), 1);
        release.no_thread = false;
        from_the_tick(&mut release, &count, vec![probe(None, &freed)]);
        for _ in 0..2 {
            let by = frees
                .recv_timeout(Duration::from_secs(10))
                .expect("not freed");
            assert_eq!(by, "replay-release-test");
        }
    }
}
