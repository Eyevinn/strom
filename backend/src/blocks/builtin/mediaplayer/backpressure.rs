//! Back-pressure from the flow to a player with `sync` off.
//!
//! Nothing paces such a player, so its bridge waits for room in the output
//! `appsrc` rather than push into a full one. The wait sits in an appsink
//! callback of the internal pipeline, where the streaming thread holds the
//! appsink's preroll lock: a pause, a seek, a file switch or a shutdown needs
//! that lock, and would hang behind a stalled consumer. Each of them calls the
//! wait off first. `appsrc`'s own `block` is not used because only a flush of
//! the flow's `appsrc` ends it.

use crate::blocks::APPSRC_MAX_TIME;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// How often a waiting bridge looks for room again.
const POLL: Duration = Duration::from_millis(5);

/// Shared by every stream of one player.
#[derive(Default)]
pub struct Backpressure {
    /// Control calls under way that need the bridge not to wait.
    released: AtomicUsize,
}

/// The bridge does not wait while this lives.
pub struct Released<'a>(&'a Backpressure);

impl Drop for Released<'_> {
    fn drop(&mut self) {
        self.0.released.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Backpressure {
    /// Call a wait off, and start none, until the guard is dropped. Take it
    /// before changing the internal pipeline's state or seeking it.
    #[must_use]
    pub fn release(&self) -> Released<'_> {
        self.released.fetch_add(1, Ordering::SeqCst);
        Released(self)
    }

    /// Never wait again: the player is shutting down.
    pub fn release_for_good(&self) {
        self.released.fetch_add(1, Ordering::SeqCst);
    }

    /// Wait until `appsrc` has room for another buffer, the wait is called off
    /// or the player is paused. A caller called off pushes all the same: the
    /// `appsrc` does not leak, so it takes the buffer over its limit.
    pub fn wait_for_room(&self, appsrc: &gst_app::AppSrc, is_paused: &AtomicBool) {
        while is_full(appsrc)
            && self.released.load(Ordering::SeqCst) == 0
            && !is_paused.load(Ordering::SeqCst)
        {
            std::thread::sleep(POLL);
        }
    }
}

/// Whether `appsrc` holds as much as it is meant to. An empty one is never
/// full, whatever its time level says after a jump in timestamps: nothing
/// would drain it.
fn is_full(appsrc: &gst_app::AppSrc) -> bool {
    let bytes = appsrc.current_level_bytes();
    bytes > 0
        && (bytes >= appsrc.max_bytes()
            || appsrc.property::<u64>("current-level-time") >= APPSRC_MAX_TIME.nseconds())
}
