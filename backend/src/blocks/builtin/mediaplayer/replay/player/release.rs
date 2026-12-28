//! What a playing player is done with after a video transition (its pictures,
//! a replaced GL blender or fitter) is freed on a thread of its own. Freeing
//! them on the output tick is what a late tick at the end of a transition
//! pointed to: hundreds of pictures in device memory go at once (#1865).
//!
//! What waits here still counts in the player's decoded budget, as each read's
//! account is dropped after its pictures.

use super::super::decode::PipelineThreads;
use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Something to free. Whatever it is, dropping it does the work.
pub(super) type Retired = Box<dyn Any + Send>;

/// The most hand-overs that wait. A transition makes a few.
const WAITING: usize = 8;
/// How long the end of a player waits for the thread before leaving it to
/// finish by itself.
const END_DEADLINE: Duration = Duration::from_secs(5);
/// Freeing that takes this long is logged.
const SLOW: Duration = Duration::from_millis(100);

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
    pub(super) fn new(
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
    pub(super) fn release(&self, batch: Vec<Retired>) -> Result<(), Vec<Retired>> {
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
