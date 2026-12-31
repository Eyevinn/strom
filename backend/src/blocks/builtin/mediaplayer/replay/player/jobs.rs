//! The decode workers' shared end of the job queue.

use parking_lot::{Mutex, MutexGuard};
use std::sync::mpsc;
use std::time::Duration;

/// How long a worker waits for a job before it looks around again.
const WAIT: Duration = Duration::from_millis(100);

/// The receiver the decode workers share.
pub(super) type JobQueue<T> = Mutex<mpsc::Receiver<T>>;

/// Wait up to [`WAIT`] for the next job, and then hand the queue to a worker
/// that waits for it. After an ordinary unlock the worker that had it took it
/// again at once, and with no jobs the other one could wait for seconds: it
/// did not see that playback had ended, and kept its decoder open (#1939).
pub(super) fn next_job<T>(rx: &JobQueue<T>) -> Result<T, mpsc::RecvTimeoutError> {
    let queue = rx.lock();
    let job = queue.recv_timeout(WAIT);
    MutexGuard::unlock_fair(queue);
    job
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    /// With no jobs, both workers get to the queue again and again.
    #[test]
    fn idle_workers_take_turns_at_the_queue() {
        let (_tx, rx) = mpsc::channel::<()>();
        let rx = JobQueue::new(rx);
        let turns = [AtomicUsize::new(0), AtomicUsize::new(0)];
        let stop = AtomicBool::new(false);
        let fewest = || turns.iter().map(|t| t.load(Ordering::Relaxed)).min();
        std::thread::scope(|scope| {
            for mine in &turns {
                let (rx, stop) = (&rx, &stop);
                scope.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = next_job(rx);
                        mine.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            // Taking turns, each has 20 after about 4 s.
            let started = Instant::now();
            while fewest() < Some(20) && started.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(50));
            }
            stop.store(true, Ordering::Relaxed);
        });
        assert!(fewest() >= Some(20), "turns of each worker: {turns:?}");
    }
}
