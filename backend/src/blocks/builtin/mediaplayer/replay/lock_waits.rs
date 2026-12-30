//! How long this thread waited for the locks an output tick takes, for the
//! line of a slow tick (#1865). Counted per thread, so per player: each has
//! its own tick thread. What other threads count is never read.

use std::cell::Cell;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The locks told apart.
#[derive(Clone, Copy)]
pub(super) enum Waited {
    /// The player's lanes.
    Lanes,
    /// The decoded pictures of a lane.
    Decoded,
    /// The group timeline's anchor.
    Anchor,
    /// The group timeline's clip queue.
    Queue,
}

/// The waits since the last [`take`].
#[derive(Clone, Copy, Default)]
pub(super) struct Waits {
    pub lanes: Duration,
    pub decoded: Duration,
    pub anchor: Duration,
    pub queue: Duration,
}

thread_local! {
    static WAITS: Cell<[Duration; 4]> = const { Cell::new([Duration::ZERO; 4]) };
}

/// Lock `m`, and count the wait as one for `which`.
pub(super) fn lock<T>(which: Waited, m: &Mutex<T>) -> MutexGuard<'_, T> {
    let started = Instant::now();
    let guard = m.lock().unwrap_or_else(|p| p.into_inner());
    let took = started.elapsed();
    WAITS.with(|waits| {
        let mut all = waits.get();
        all[which as usize] += took;
        waits.set(all);
    });
    guard
}

/// This thread's waits, and start counting anew.
pub(super) fn take() -> Waits {
    let [lanes, decoded, anchor, queue] = WAITS.with(|w| w.replace([Duration::ZERO; 4]));
    Waits {
        lanes,
        decoded,
        anchor,
        queue,
    }
}
