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

/// The most hand-overs that wait. A transition makes a few, a clip change one.
const WAITING: usize = 8;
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
    /// Hand `batch` to the player's release thread, started now if there is
    /// none. It is freed here only when there is no such thread or it is too
    /// far behind.
    pub(super) fn hand_over(&self, batch: Vec<Retired>) {
        let refused = {
            let mut releaser = lock(&self.releaser);
            if releaser.is_none() {
                let waiting = &self.holding.release_waiting;
                match Releaser::new(&self.block_id, &self.threads, waiting) {
                    Ok(r) => *releaser = Some(r),
                    Err(e) => warn!(
                        "Replay {}: no thread to free pictures: {}",
                        self.block_id, e
                    ),
                }
            }
            match releaser.as_ref() {
                Some(r) => r.release(batch).map_err(|batch| {
                    warn!(
                        "Replay {}: the release thread is behind: freeing on the output tick",
                        self.block_id
                    );
                    batch
                }),
                None => Err(batch),
            }
        };
        // Outside the lock.
        drop(refused);
    }

    /// End the release thread, waiting for it with a deadline.
    pub(super) fn end_release(&self) {
        let releaser = lock(&self.releaser).take();
        drop(releaser);
    }
}

/// The release thread of one player.
pub(super) struct Releaser {
    /// `None` once the thread is told to end.
    work: Option<mpsc::SyncSender<Vec<Retired>>>,
    /// Disconnected when the thread has ended.
    ended: mpsc::Receiver<()>,
    block_id: String,
    /// Batches handed over and not freed yet, for the player's log.
    waiting: Arc<AtomicUsize>,
}

impl Releaser {
    /// Start the thread, with the settings of the flow `threads` belongs to.
    /// `count` is kept at the number of batches not freed yet.
    fn new(
        block_id: &str,
        threads: &PipelineThreads,
        count: &Arc<AtomicUsize>,
    ) -> std::io::Result<Self> {
        let (work, waiting) = mpsc::sync_channel::<Vec<Retired>>(WAITING);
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
            waiting: Arc::clone(count),
        })
    }

    /// Hand `batch` over without waiting. It comes back when too much waits
    /// already, or the thread is gone.
    fn release(&self, batch: Vec<Retired>) -> Result<(), Vec<Retired>> {
        let Some(work) = &self.work else {
            return Err(batch);
        };
        // Before the thread can have it.
        self.waiting.fetch_add(1, Ordering::Relaxed);
        work.try_send(batch).map_err(|e| {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
            let (mpsc::TrySendError::Full(batch) | mpsc::TrySendError::Disconnected(batch)) = e;
            batch
        })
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
