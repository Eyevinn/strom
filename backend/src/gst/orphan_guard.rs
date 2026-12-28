//! Drive to NULL any element a bin removes from itself while it is still running.
//!
//! An element disposed above NULL never ran its READY→NULL transition, so the
//! UDP sockets, streaming threads and file descriptors it opened on the way up
//! are still open when the last reference goes:
//!
//! ```text
//! GStreamer-CRITICAL: Trying to dispose element bin31, but it is in PAUSED
//! instead of the NULL state.
//! ```
//!
//! A bin drives its children to whatever state it is driven to and only lets go
//! of one at NULL, so the only way in is a child removed from a different
//! thread than the one running the parent's state change.
//!
//! `whipserversrc` does exactly that. Each WHIP session lives in a plain
//! `GstBin` holding the session's `webrtcbin`, and `webrtcsrc` ends a session by
//! taking that bin to NULL and removing it — on its own thread
//! (`State::finalize_session` in gst-plugins-rs `net/webrtc`, via
//! `RUNTIME.spawn_blocking`). Nothing waits for it: the guard `unprepare()`
//! blocks on is cleared at the top of that task, before it touches the bin.
//!
//! Strom's abrupt-drop teardown runs into it because both are woken by the same
//! `notify::ice-connection-state` emission, and `webrtcsrc`'s handler is
//! connected first, so the removal lands in the middle of the pipeline's descent.
//!
//! A plain child at NULL is left alone by a downward transition, but
//! `gst_bin_element_set_state` recurses into a `GstBin` unconditionally ("always
//! recurse into bins so that we can set the base time"), which is why it is the
//! session bin, and not the elements inside it, that gets raised.
//!
//! The bin leaves the pipeline before the descent can reach it again, so nothing
//! takes it back to NULL. Waiting for `set_state(NULL)` to settle does not help:
//! PAUSED is a step on the way down, so the raise has already happened by the
//! time it returns.
//!
//! Strom cannot make the removal wait, so it catches the element on the way out.
//! `element-removed` fires with no bin lock held and the child already
//! unparented — the one point where the state can still be fixed.

use gstreamer as gst;
use gstreamer::prelude::*;
use tracing::{debug, warn};

/// Guard every element `bin` removes from itself.
///
/// Locking the state before setting it is what makes this safe against a
/// removal that lands *during* the parent's transition. `gst_bin_element_set_state`
/// reads the locked flag under the child's state lock, so whichever thread gets
/// there second sees the effect of the first: either the parent skips the child
/// outright, or this call queues behind the raise and takes it back down.
pub fn install(bin: &gst::Bin) {
    // Captures nothing. Both the bin and the removed element arrive as
    // arguments, so this handler cannot form the reference cycle that a
    // captured `gst::Element`/`gst::Bin` clone would.
    bin.connect_element_removed(|bin, element| {
        // Read for the log only. It can still say NULL while the parent's
        // cascade holds the state lock mid-raise, so it is never a reason to
        // skip the work below.
        let state = element.current_state();
        if state == gst::State::Null {
            debug!(
                "Orphan guard: '{}' was removed from '{}' at NULL",
                element.name(),
                bin.name()
            );
        } else {
            warn!(
                "Orphan guard: '{}' was removed from '{}' in {:?}, forcing it to NULL",
                element.name(),
                bin.name(),
                state
            );
        }

        element.set_locked_state(true);
        if let Err(e) = element.set_state(gst::State::Null) {
            warn!(
                "Orphan guard: failed to set '{}' to NULL after removal: {:?}",
                element.name(),
                e
            );
        }
    });
}

/// Whether `element` is what `webrtcsrc` removes when it ends a session: a plain
/// `GstBin` (not a subclass) with a `webrtcbin` as a direct child, or a
/// `webrtcbin` itself.
///
/// Matching the shape instead of a name keeps the guard off everything else a
/// `BaseWebRTCSrc` bin removes. The shape comes from the `whipserversrc` notes
/// at the top of this file; it is UNVERIFIED for the `webrtcsrc` version in
/// `Cargo.lock` (the sources were not at hand when this was written).
fn is_webrtc_session(element: &gst::Element) -> bool {
    let is_webrtcbin = |e: &gst::Element| {
        e.factory()
            .is_some_and(|f| f.name().as_str() == "webrtcbin")
    };
    if is_webrtcbin(element) {
        return true;
    }
    if element.type_() != gst::Bin::static_type() {
        return false;
    }
    let Some(bin) = element.downcast_ref::<gst::Bin>() else {
        return false;
    };
    bin.iterate_elements()
        .into_iter()
        .flatten()
        .any(|child| is_webrtcbin(&child))
}

/// [`install`] for a `BaseWebRTCSrc` bin (`whepclientsrc`), with two differences.
///
/// - It acts only on a WebRTC session (see [`is_webrtc_session`]). `webrtcsrc`
///   removes other children too, and `whepclientsrc` is not known to remove
///   only finished sessions. A blanket guard on it failed the existing WHEP
///   tests (#1320).
/// - It never takes the element to NULL on the calling thread. `element-removed`
///   is emitted from whichever thread removes the child, which may be a
///   streaming or signal thread, and a NULL transition joins the element's
///   threads. The state is locked here, which does not block, and the
///   transition runs on a GStreamer thread-pool thread (`call_async`). The lock
///   is what keeps the parent's descent from raising the element again; once the
///   transition is queued behind a raise in flight, it takes the element back down.
///
/// The element stays locked afterwards. It has no parent, so there is no bin
/// whose transitions it could miss.
pub fn install_for_webrtc_sessions(bin: &gst::Bin) {
    // Captures nothing, as in `install`.
    bin.connect_element_removed(|bin, element| {
        if !is_webrtc_session(element) {
            return;
        }

        let state = element.current_state();
        if state == gst::State::Null {
            debug!(
                "Orphan guard: session '{}' was removed from '{}' at NULL",
                element.name(),
                bin.name()
            );
        } else {
            warn!(
                "Orphan guard: session '{}' was removed from '{}' in {:?}, forcing it to NULL",
                element.name(),
                bin.name(),
                state
            );
        }

        element.set_locked_state(true);
        element.call_async(|element| {
            if let Err(e) = element.set_state(gst::State::Null) {
                warn!(
                    "Orphan guard: failed to set '{}' to NULL after removal: {:?}",
                    element.name(),
                    e
                );
            }
        });
    });
}
