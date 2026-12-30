//! Keeps a second "ICE gathering complete" of a WHIP publisher's session away
//! from the WHIP server signaller, which aborts the process on it.
//!
//! `whipserversrc`'s signaller (gst-plugin-webrtc 0.15, `whip_signaller`)
//! connects a `notify::ice-gathering-state` handler to the session's webrtcbin
//! in its `webrtcbin-ready` handler. Each time that handler reads `complete`,
//! it takes the sender that carries the SDP answer to the waiting POST out of a
//! map with `.expect("SDP answer Sender needs to be valid")`, while it holds
//! the signaller's settings lock. The sender is there exactly once per session,
//! so a second `complete` on the same webrtcbin panics. The handler is a GObject
//! signal callback and cannot unwind, so the panic aborts Strom; any thread
//! that was waiting for the lock panics on `PoisonError` as well.
//!
//! webrtcbin can go back from `complete` to `gathering` and then reach
//! `complete` again. Any notify that reads `complete` after the first one does
//! the same.
//!
//! The answer has already gone out with the first `complete`, so the signaller
//! has nothing left to do on a later one. This guard is connected from the
//! session's `deep-element-added` handler. `webrtcsrc` (the base of
//! `whipserversrc`) puts the webrtcbin into its session bin and adds that bin
//! to itself, which makes GStreamer emit `deep-element-added` for the webrtcbin,
//! and only afterwards emits `webrtcbin-ready`. The guard is therefore connected
//! before the signaller's handler, runs first, and on every `complete` after the
//! first it stops the emission before the signaller's handler sees it.
//!
//! Unlike `webrtcsink` (WHEP Output), `webrtcsrc` has no `consumer-added`
//! signal, and the signaller connects to `webrtcbin-ready` when it is created,
//! so a handler of Strom's on that signal would run after the signaller's.

use std::sync::atomic::{AtomicBool, Ordering};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_webrtc::WebRTCICEGatheringState;
use tracing::warn;

const NOTIFY_SIGNAL: &str = "notify::ice-gathering-state";

/// Let the first `complete` of `webrtcbin` through and stop every later one.
///
/// Call it from the `deep-element-added` handler of the session's
/// `whipserversrc`, when `webrtcbin` is the element added.
pub(super) fn install(webrtcbin: &gst::Element, instance_id: &str) {
    if webrtcbin.find_property("ice-gathering-state").is_none() {
        return;
    }
    let instance_id = instance_id.to_string();
    let completed = AtomicBool::new(false);
    webrtcbin.connect_notify(Some("ice-gathering-state"), move |webrtcbin, _pspec| {
        let state = webrtcbin.property::<WebRTCICEGatheringState>("ice-gathering-state");
        if state != WebRTCICEGatheringState::Complete {
            return;
        }
        if completed.swap(true, Ordering::SeqCst) {
            warn!(
                "WHIP Input {}: ICE gathering completed again for session {}; \
                 not passing it on to the WHIP server signaller, which would abort",
                instance_id,
                webrtcbin.name()
            );
            webrtcbin.stop_signal_emission_by_name(NOTIFY_SIGNAL);
        }
    });
}
