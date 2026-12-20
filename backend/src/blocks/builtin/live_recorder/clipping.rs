//! Keep a corrupt audio trim away from the muxer.
//!
//! `isofmp4mux` computes an edit list from a `GstAudioClippingMeta` (samples to
//! cut from either end of a packet). With FFmpeg 9.1, gst-libav fills that meta
//! from the packet's compressed bytes, so `avenc_aac` output carries arbitrary
//! 32-bit counts, and the muxer panics on them in a build with overflow checks.
//! See `docs/UPSTREAM_NOTES.md`.

use gstreamer as gst;
use gstreamer::prelude::*;

/// More samples than any encoder trims: AAC priming is about 2100 samples, and
/// an end trim is shorter than one frame.
const MAX_TRIM_SAMPLES: u64 = 8192;

fn is_impossible(value: gst::GenericFormattedValue) -> bool {
    matches!(value, gst::GenericFormattedValue::Default(Some(v)) if u64::from(v) > MAX_TRIM_SAMPLES)
}

/// Remove an impossible trim from every buffer leaving `queue`. A plausible one
/// stays.
pub(super) fn remove_impossible_trim(queue: &gst::Element) {
    let Some(src) = queue.static_pad("src") else {
        return;
    };
    // Per buffer, but audio only (~50 per second): a meta lookup, and the buffer
    // is made writable only when its trim is corrupt.
    src.add_probe(gst::PadProbeType::BUFFER, |_pad, info| {
        let corrupt = info.buffer().is_some_and(|buffer| {
            buffer
                .meta::<gstreamer_audio::AudioClippingMeta>()
                .is_some_and(|meta| is_impossible(meta.start()) || is_impossible(meta.end()))
        });
        if corrupt {
            if let Some(buffer) = info.buffer_mut() {
                if let Some(meta) = buffer
                    .make_mut()
                    .meta_mut::<gstreamer_audio::AudioClippingMeta>()
                {
                    // Cannot fail: only pooled and locked metas are refused.
                    let _ = meta.remove();
                }
            }
        }
        gst::PadProbeReturn::Ok
    });
}
