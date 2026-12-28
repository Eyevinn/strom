//! Where nobody seeks, the PCR is cleared in what the player's demuxer reads.
//!
//! `tsdemux` moves every timestamp early behind a hole in the PCR, which a
//! file with its PCR on the video PID has wherever video is missing
//! (`docs/UPSTREAM_NOTES.md`, #1727). With only the first PCR left (see
//! [`super::pcr`]) it has no hole to act on, but it needs the PCRs to seek by
//! time and to tell the duration. So only a playlist that plays once does
//! this (`MediaPlayerState::plays_once`).

use super::pcr::StreamClearer;
use super::state::MediaPlayerState;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::debug;

/// Clear the PCRs in what every `tsdemux` inside `source` reads, if the player
/// plays once.
pub(super) fn clear_pcr_where_nobody_seeks(source: &gst::Element, state: &Arc<MediaPlayerState>) {
    let state = Arc::downgrade(state);
    source.connect("deep-element-added", false, move |args| {
        let element = args.get(2)?.get::<gst::Element>().ok()?;
        if element.factory().is_none_or(|f| f.name() != "tsdemux") {
            return None;
        }
        if !state.upgrade()?.plays_once() {
            return None;
        }
        debug!(
            "Media Player: clearing the PCR in what {} reads",
            element.name()
        );
        clear_on(&element.static_pad("sink")?);
        None
    });
}

/// Run a [`StreamClearer`] over what arrives on a demuxer's sink pad, pushed
/// to it or pulled by it.
///
/// A buffer probe, as the bytes have to change on their way into the demuxer
/// and no element of the source bin's making can be told to do it. It takes no
/// lock and allocates nothing of its own; only a buffer whose memory is shared
/// is copied to be written.
///
/// Bytes only: input in a time segment (a live source) has `tsdemux` follow
/// the PCRs as a clock, and is left alone.
fn clear_on(pad: &gst::Pad) {
    let clearer = StreamClearer::default();
    let in_time = AtomicBool::new(false);
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            match &mut info.data {
                Some(gst::PadProbeData::Event(event)) => {
                    if let gst::EventView::Segment(segment) = event.view() {
                        let time = segment.segment().format() == gst::Format::Time;
                        in_time.store(time, Ordering::Relaxed);
                    }
                }
                Some(gst::PadProbeData::Buffer(buffer)) if !in_time.load(Ordering::Relaxed) => {
                    let offset = Some(buffer.offset()).filter(|&offset| offset != u64::MAX);
                    if let Ok(mut map) = buffer.make_mut().map_writable() {
                        clearer.clear(offset, map.as_mut_slice());
                    }
                }
                _ => {}
            }
            gst::PadProbeReturn::Ok
        },
    );
}
