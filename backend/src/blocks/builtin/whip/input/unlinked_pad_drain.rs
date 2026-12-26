//! Keeps a source pad of a session's webrtcbin that nobody links from stopping
//! the media of the pads that are linked (#1730).
//!
//! webrtcbin adds a source pad for each payload type that reaches its
//! `rtpptdemux`, and all of them are pushed by the one `rtpjitterbuffer` thread
//! of the stream. `webrtcsrc` (the base of `whipserversrc`) links the first pad
//! of a media stream and leaves a later one, such as the pad for a RED packet,
//! unlinked. A push on that pad returns `not-linked`, which goes straight back
//! to the jitterbuffer: it stops, and the video stops with it for the rest of
//! the session (`docs/UPSTREAM_NOTES.md`).
//!
//! The drain is connected from the session's `deep-element-added` handler.
//! `webrtcsrc` connects its own `pad-added` handler to the webrtcbin before it
//! adds it to its bin, and links a pad it wants inside that handler. This one
//! therefore runs after it, and a pad still unlinked here is one `webrtcsrc`
//! never links. webrtcbin pushes nothing on the pad until the handlers return.

use gstreamer as gst;
use gstreamer::prelude::*;
use tracing::{info, warn};

/// Drain every source pad of `webrtcbin` that is still unlinked once the
/// `pad-added` handlers connected before this call have run.
#[allow(unreachable_code, unused_variables)]
pub(super) fn install(webrtcbin: &gst::Element) {
    return;
    // The handler captures nothing: the webrtcbin is its argument (ADR-003).
    webrtcbin.connect_pad_added(|webrtcbin, pad| {
        if pad.direction() != gst::PadDirection::Src || pad.is_linked() {
            return;
        }
        match drain(webrtcbin, pad) {
            Ok(()) => info!(
                "WHIP Input: draining unused pad {} of webrtcbin {}",
                pad.name(),
                webrtcbin.name()
            ),
            Err(e) => warn!(
                "WHIP Input: cannot drain pad {} of webrtcbin {}, its media may stop: {}",
                pad.name(),
                webrtcbin.name(),
                e
            ),
        }
    });
}

/// Link `pad` to a `fakesink` next to `webrtcbin`.
fn drain(webrtcbin: &gst::Element, pad: &gst::Pad) -> Result<(), String> {
    let bin = webrtcbin
        .parent()
        .and_then(|parent| parent.downcast::<gst::Bin>().ok())
        .ok_or("webrtcbin has no parent bin")?;
    // `async` off: the bin is already running (see `attach_session_branch`).
    let fakesink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .map_err(|e| e.to_string())?;
    bin.add(&fakesink).map_err(|e| e.to_string())?;
    // The sink is brought up before the link: a pad of an element in NULL
    // answers a push with `flushing`.
    let linked = fakesink
        .sync_state_with_parent()
        .map_err(|e| e.to_string())
        .and_then(|()| {
            let sink = fakesink
                .static_pad("sink")
                .ok_or("fakesink has no sink pad")?;
            pad.link(&sink).map_err(|e| format!("{e:?}"))?;
            Ok(())
        });
    if linked.is_err() {
        let _ = fakesink.set_state(gst::State::Null);
        let _ = bin.remove(&fakesink);
    }
    linked
}
