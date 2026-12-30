//! Recorder block for writing audio/video streams to file.
//!
//! Uses splitmuxsink with mp4mux (default), matroskamux, or mpegtsmux for container format.
//! Supports automatic file splitting by time or size.
//!
//! Only pre-encoded material is accepted — the recorder does not encode.
//! Use encoder blocks upstream if you have raw video/audio (e.g. after WHIP ingest).
//!
//! Input handling (dynamic parser insertion via pad probe):
//! - Video: H.264 -> h264parse (config-interval=-1), H.265 -> h265parse (config-interval=-1)
//! - Audio: AAC -> aacparse, MP3 -> mpegaudioparse, AC3 -> ac3parse, Opus -> opusparse, DTS -> dcaparse
//! - Raw video/audio: rejected with a clear error message
//!
//! Pipeline structure:
//! ```text
//! video_in (branch guard) --[pad probe]--> [parser] --> splitmuxsink:video_0
//! audio_in_N (branch guard) --[pad probe]--> [parser chain] --> splitmuxsink:audio_0..N
//! ```
//!
//! splitmuxsink stalls forever on a pad that is never fed, so sink pads are requested at
//! pipeline start for connected tracks only — not for every configured track, and not
//! lazily from the pad probes.
//!
//! The sink itself stays locked until a track's caps arrive, so a recorder whose input
//! never carries data cannot hold the pipeline out of PLAYING (see
//! `prepare_idle_recording_sink`). The `ts_passthrough` multifilesink is locked the same
//! way, from the single caps probe on its static input.
//!
//! A track that carried data and then stopped is a different matter: splitmuxsink goes on
//! waiting for it and the whole recording freezes. `spawn_track_stall_watchdog` ends such
//! a track so the others keep recording.
//!
//! Output files are written to: {media_path}/{output_dir}/{filename_prefix}_%05d.{ext}

use super::branch_guard::branch_guard_input;
use super::inputs::input_is_connected;
use super::refusal::{
    accept_any_caps, audio_refusal, refuse_input, refuse_video_codec_change, video_refusal,
};
use crate::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult, BlockBuilder};
use chrono;
use gst::glib::prelude::ToValue;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use strom_types::{
    block::{EnumValue, *},
    PropertyValue, *,
};
use tracing::{debug, error, info, warn};

mod reservation;

pub struct RecorderBuilder;

// Default values
const BLOCK_NAME: &str = "Recorder";
const DEFAULT_OUTPUT_DIR: &str = "recordings";
const DEFAULT_FILENAME_PREFIX: &str = "recording";
const DEFAULT_CONTAINER: &str = "mp4";
const DEFAULT_MAX_SIZE_TIME_SECS: u64 = 0; // 0 = unlimited
const DEFAULT_MAX_SIZE_BYTES: u64 = 0; // 0 = unlimited
const DEFAULT_MAX_DURATION_MINS: u64 = 0; // 0 = disabled
const DEFAULT_COMPACT_MP4: bool = false;
const DEFAULT_NUM_VIDEO_TRACKS: usize = 1;
const DEFAULT_NUM_AUDIO_TRACKS: usize = 1;

/// Element ID suffix for splitmuxsink, used by the API to look it up via PipelineManager.
pub const SPLITMUXSINK_SUFFIX: &str = "splitmuxsink";

/// Keep a recorder with nothing to record out of the pipeline's state changes.
///
/// A sink only completes READY->PAUSED once it has prerolled a buffer, so a
/// recorder whose input never carries data holds the whole pipeline short of
/// PLAYING — and a flow where only some inputs are live has recorders in
/// exactly that position. Locked, the sink sits in NULL and writes no file
/// until `activate_recording_sink` brings it in on a track's first caps.
///
/// Lock only. The sink is a `splitmuxsink` or, for `ts_passthrough`, a
/// `multifilesink`, and only the first is a `GstBin`: see
/// `absorb_recording_sink_async_start` for the second half.
fn prepare_idle_recording_sink(sink: &gst::Element) {
    sink.set_locked_state(true);
}

/// Let the `splitmuxsink` bin absorb its own async state change.
///
/// Unlocked in a running pipeline, the sink still has to preroll, and its
/// ASYNC_START would otherwise reach the pipeline and flip a PLAYING flow to
/// PAUSED (and broadcast `FlowStateChanged`) until the first buffers land. With
/// `async-handling` the bin absorbs it, as the late-joining decodebins of the WHIP
/// and TS inputs do. It does not hide a preroll failure: an ERROR still reaches
/// the pipeline bus.
///
/// `async-handling` is a `GstBin` property; setting it on a non-bin element panics.
/// The `ts_passthrough` `multifilesink` is a `GstBaseSink`, has no such property,
/// and keeps its previous behaviour (locked only).
fn absorb_recording_sink_async_start(splitmuxsink: &gst::Element) {
    debug_assert!(splitmuxsink.is::<gst::Bin>());
    splitmuxsink.set_property("async-handling", true);
}

/// Bring the recording sink into the running pipeline, from the caps probe of a
/// track that is about to be linked to it. Idempotent across tracks.
///
/// Not `sync_state_with_parent`: the probe runs on a streaming thread, often
/// while the pipeline is still on its way to PAUSED, and that call takes the sink
/// straight to PLAYING. The pipeline then asks the sink for PAUSED and PLAYING
/// again. With `async-handling`, `splitmuxsink` continues its own state change
/// on another thread after its first preroll, and GStreamer drops that
/// continuation if the target changed in between. The sink stays short of
/// PLAYING for good and the pipeline never posts EOS (#1749). So the sink is
/// never taken further than the pipeline has asked of its children.
fn activate_recording_sink(sink: &gst::Element, instance_id: &str) {
    sink.set_locked_state(false);
    let Some(parent) = sink
        .parent()
        .and_then(|p| p.downcast::<gst::Element>().ok())
    else {
        error!("Recorder {}: recording sink has no parent", instance_id);
        return;
    };
    loop {
        let target = state_for_joining_child(&parent);
        if let Err(e) = sink.set_state(target) {
            error!(
                "Recorder {}: failed to bring recording sink to {:?}: {}",
                instance_id, target, e
            );
            return;
        }
        // The pipeline may have moved on, and already passed the sink, while
        // it was being set: then follow it.
        if state_for_joining_child(&parent) == target {
            return;
        }
    }
}

/// The state a child joining `parent` can be set to without getting ahead of it.
///
/// Until `parent` has reached PAUSED that is PAUSED at most, whatever its final
/// target: its own PAUSED->PLAYING pass comes later and takes the child along.
fn state_for_joining_child(parent: &gst::Element) -> gst::State {
    let (_, current, pending) = parent.state(gst::ClockTime::ZERO);
    match pending {
        gst::State::VoidPending => current,
        pending if current < gst::State::Paused => pending.min(gst::State::Paused),
        pending => pending,
    }
}

/// How long the muxer may accept nothing at all before the recorder ends the
/// track it is waiting for.
///
/// The trigger is the whole recording being frozen, not one quiet input, so this
/// is already well past anything a live source does normally — a WHIP seat's
/// jitter buffer runs at 400 ms. Ending a track is not reversible: the recording
/// keeps the tracks that are still running, but the one that ended does not come
/// back. That is why a frozen recording is not enough on its own, and the queues
/// feeding the muxer have to show one track dry while another is backed up (see
/// `watch_tracks`).
const TRACK_STALL_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the stall watchdog looks. Also how quickly it notices the pipeline
/// is gone and stops.
const TRACK_STALL_POLL: Duration = Duration::from_millis(500);

/// `TRACK_STALL_TIMEOUT` for stall watchdogs started from now on, in milliseconds;
/// 0 keeps the default. Set by [`set_track_stall_timeout_for_tests`] only.
static TRACK_STALL_TIMEOUT_OVERRIDE_MS: AtomicU64 = AtomicU64::new(0);

/// Shorten the track stall timeout for every recorder this process starts from
/// now on, so a test can watch a recording through a stall without waiting out
/// five seconds of it. Process-wide: call it only from a test binary in which
/// every recorder should run with the shorter timeout.
#[doc(hidden)]
pub fn set_track_stall_timeout_for_tests(timeout: Duration) {
    TRACK_STALL_TIMEOUT_OVERRIDE_MS.store(timeout.as_millis() as u64, Ordering::Relaxed);
}

fn track_stall_timeout() -> Duration {
    match TRACK_STALL_TIMEOUT_OVERRIDE_MS.load(Ordering::Relaxed) {
        0 => TRACK_STALL_TIMEOUT,
        ms => Duration::from_millis(ms),
    }
}

/// What the stall watchdog knows about one track, written by that track's probes.
struct TrackActivity {
    /// Milliseconds since the recorder's epoch when the muxer last took a buffer
    /// from this track. 0 = it never has.
    last_muxed_ms: AtomicU64,
    /// Running time of that buffer, in milliseconds: how far this track has carried
    /// the recording, in the form splitmuxsink compares between its pads.
    last_muxed_running_ms: AtomicU64,
    /// `base - start` of this track's segment, added to a PTS to reach running time.
    running_time_offset_ns: AtomicI64,
    /// Set once this track has left the recording — the watchdog ended it, or the
    /// caps probe handed its sink pad back. The input probe then drops buffers, so
    /// upstream never sees the flow error a dead branch would return: a WHIP seat's
    /// encoder feeds the vision mixer through the same tee, and must not be stopped
    /// along with the recording.
    retired: AtomicBool,
}

/// A track the stall watchdog is responsible for.
struct WatchedTrack {
    /// "video 0" / "audio 1" — for the log line, built once at setup.
    label: String,
    input: gst::glib::WeakRef<gst::Element>,
    /// The splitmuxsink sink pad this track holds. Its peer is the track's queue.
    muxer_pad: gst::glib::WeakRef<gst::Pad>,
    activity: Arc<TrackActivity>,
}

/// Drop this track's buffers at the block boundary once it has left the recording.
///
/// Without it the branch answers upstream with a flow error, and a WHIP seat's
/// encoder — which feeds the vision mixer through the same tee — stops with it.
///
/// It has to be the branch guard's **sink** pad. `end_stalled_track` retires a track by
/// pushing EOS out of the src pad, and `gst_pad_push` answers `GST_FLOW_EOS` from
/// that sticky flag before it dispatches any probe — so a drop probe on the src pad
/// stops running at the one moment it is needed.
///
/// Events have to be dropped as well as buffers, and that is what makes this a
/// correctness matter rather than a tidiness one. An encoder upstream of the block
/// emits a sticky TAG event every so often. Forwarding one into a pad that already
/// carries EOS fails, `push_sticky` turns that refusal into `GST_FLOW_ERROR`, and
/// the error travels back to the seat's source, which pauses its streaming task and
/// never restarts. A buffer probe alone lets those events straight through.
///
/// Flush events are deliberately not covered: they carry pad state that has to
/// reach the branch even after it has left the recording.
///
/// These are the hottest paths in the pipeline, so this is one relaxed atomic load
/// and nothing else.
fn add_retired_input_probe(pad: &gst::Pad, activity: &Arc<TrackActivity>) {
    let activity = Arc::clone(activity);
    pad.add_probe(
        gst::PadProbeType::BUFFER
            | gst::PadProbeType::BUFFER_LIST
            | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_pad, _info| {
            if activity.retired.load(Ordering::Relaxed) {
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        },
    );
}

/// Record what the muxer takes from this track: when, and how far it carried the
/// recording. Measured at the splitmuxsink sink pad rather than at the block's
/// input, because the input goes quiet whatever the cause — once the muxer stops,
/// backpressure reaches every input within a second and they all look equally
/// dead.
///
/// Position is kept as running time, not as the raw PTS. The two are far apart
/// here — a WHIP seat's video arrives with a timestamp offset its audio does not
/// have — and running time is what splitmuxsink itself compares between pads, so
/// it is the only form in which two tracks can be ranked against each other.
///
/// A buffer with no PTS is dropped: `mp4mux` answers one with "Buffer has no PTS"
/// and errors the whole pipeline, which takes the seat's video with it. `aacparse`
/// emits one when it drains a partial frame at EOS, so ending a track produces
/// exactly this buffer.
///
/// The segment arrives as an event, and events on a muxer sink pad are rare, so
/// the conversion is folded into an offset there and the buffer path stays at two
/// relaxed atomic stores plus `Instant::elapsed` on the vDSO fast path.
fn add_muxer_intake_probe(pad: &gst::Pad, activity: &Arc<TrackActivity>, epoch: Instant) {
    let segment_activity = Arc::clone(activity);
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_pad, info| {
        let Some(gst::PadProbeData::Event(event)) = info.data.as_ref() else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Segment(segment) = event.view() else {
            return gst::PadProbeReturn::Ok;
        };
        if let Some(segment) = segment.segment().downcast_ref::<gst::ClockTime>() {
            let base = segment.base().unwrap_or(gst::ClockTime::ZERO).nseconds() as i64;
            let start = segment.start().unwrap_or(gst::ClockTime::ZERO).nseconds() as i64;
            let offset = segment.offset().unwrap_or(gst::ClockTime::ZERO).nseconds() as i64;
            segment_activity
                .running_time_offset_ns
                .store(base - start - offset, Ordering::Relaxed);
        }
        gst::PadProbeReturn::Ok
    });

    let activity = Arc::clone(activity);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
        let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_ref() else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(pts) = buffer.pts() else {
            return gst::PadProbeReturn::Drop;
        };
        let offset_ns = activity.running_time_offset_ns.load(Ordering::Relaxed);
        let running_ns = (pts.nseconds() as i64).saturating_add(offset_ns).max(0);
        activity
            .last_muxed_running_ms
            .store(running_ns as u64 / 1_000_000, Ordering::Relaxed);
        activity
            .last_muxed_ms
            .store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
}

/// End a track, so the muxer stops waiting for it.
///
/// splitmuxsink holds a GOP until every one of its sink pads has advanced past it,
/// so a single track that stops freezes the whole recording — and, through the tee
/// that feeds the recorder, every other branch of that source with it. EOS is what
/// takes a pad out of that wait. A GAP event does not: splitmuxsink ignores it on a
/// non-reference stream, so the track has to end rather than idle.
///
/// The EOS is pushed from the watchdog thread rather than from an IDLE probe. By
/// the time a track has stalled, the thread that fed it is usually parked inside
/// `gst_pad_push` on this very pad, so the pad never goes idle and an IDLE probe
/// would never run. A branch guard src pad has no task of its own, so its stream lock
/// is free and the push goes straight through.
fn end_stalled_track(input: &gst::Element, activity: &TrackActivity) {
    if activity.retired.swap(true, Ordering::SeqCst) {
        return;
    }
    push_track_eos(input);
}

/// Send EOS into the track's chain, from its branch guard.
fn push_track_eos(input: &gst::Element) {
    let Some(pad) = input.static_pad("src") else {
        return;
    };
    if !pad.push_event(gst::event::Eos::new()) {
        warn!(
            "Recorder: {} refused the EOS that would end its track",
            pad.parent()
                .map(|p| p.name().to_string())
                .unwrap_or_default()
        );
    }
}

/// Refused video tracks that were not ended, for the stop drain to end.
type HeldTracks = Arc<Mutex<Vec<gst::glib::WeakRef<gst::Element>>>>;

/// Take a refused video track, which has been recorded, out of the recording.
///
/// It is ended only while another of the `connected` tracks is still in it.
/// Ending the last one would end `splitmuxsink`, the block's only sink, and the
/// pipeline would post EOS while the source still runs (#931). The last one is
/// put in `held` instead, and [`finish_held_tracks`] ends it on the stop.
fn end_refused_track(
    input: &gst::Element,
    activity: &TrackActivity,
    connected: &OnceLock<Vec<Arc<TrackActivity>>>,
    held: &HeldTracks,
) {
    // Retired first, so that two tracks refused at the same time cannot each
    // count on the other.
    if activity.retired.swap(true, Ordering::SeqCst) {
        return;
    }
    let others_open = connected
        .get()
        .is_some_and(|all| all.iter().any(|t| !t.retired.load(Ordering::SeqCst)));
    if others_open {
        push_track_eos(input);
    } else if let Ok(mut held) = held.lock() {
        held.push(input.downgrade());
    }
}

/// How long a stop waits for `splitmuxsink` to finish a held track's file.
const HELD_TRACK_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// The stop drain: end the tracks in `held` and wait until the file is
/// finished. A stop sets the pipeline to NULL without EOS, and a muxer that
/// gets no more data would leave out what it took in since it last wrote its
/// index.
fn finish_held_tracks(held: &HeldTracks, splitmuxsink: &gst::Element) {
    let inputs: Vec<gst::Element> = match held.lock() {
        Ok(held) => held.iter().filter_map(|i| i.upgrade()).collect(),
        Err(_) => return,
    };
    if inputs.is_empty() {
        return;
    }
    let Some(bin) = splitmuxsink.downcast_ref::<gst::Bin>() else {
        return;
    };
    // EOS at splitmuxsink's own file sink: the muxer has written everything.
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    for sink in bin.iterate_sinks().into_iter().flatten() {
        let Some(pad) = sink.static_pad("sink") else {
            continue;
        };
        let tx = tx.clone();
        pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_pad, info| {
            if let Some(gst::PadProbeData::Event(event)) = info.data.as_ref() {
                if event.type_() == gst::EventType::Eos {
                    let _ = tx.try_send(());
                }
            }
            gst::PadProbeReturn::Ok
        });
    }
    drop(tx);
    for input in &inputs {
        push_track_eos(input);
    }
    if rx.recv_timeout(HELD_TRACK_DRAIN_TIMEOUT).is_err() {
        warn!(
            "Recorder: the file was not finished within {:?}; it may end short",
            HELD_TRACK_DRAIN_TIMEOUT
        );
    }
}

/// Watch the recording and end a track that has stopped the muxer.
///
/// Only tracks that hold a splitmuxsink pad are watched, and only from the muxer's
/// first buffer on that pad. A connected track that never carries one is not
/// covered: the muxer does wait for it just the same, but the timeout would then be
/// counting against a publisher that has not connected yet, whose track is meant to
/// start late.
///
/// The thread holds weak references only and stops within a poll interval of the
/// pipeline being torn down, so it cannot outlive its flow.
fn spawn_track_stall_watchdog(
    instance_id: &str,
    splitmuxsink: &gst::Element,
    tracks: Vec<WatchedTrack>,
    epoch: Instant,
) {
    if tracks.len() < 2 {
        // One track cannot be held up by another, and ending it would end the
        // recording rather than rescue it.
        return;
    }
    let splitmuxsink_weak = splitmuxsink.downgrade();
    let block_id = instance_id.to_string();

    let spawned = std::thread::Builder::new()
        .name(format!("rec-stall-{}", instance_id))
        .spawn(move || watch_tracks(&block_id, splitmuxsink_weak, &tracks, epoch));

    if let Err(e) = spawned {
        error!(
            "Recorder {}: failed to start the track stall watchdog: {} — a track that stops will freeze this recording",
            instance_id, e
        );
    }
}

/// Buffers waiting in the queue that feeds this splitmuxsink pad, or `None` while
/// the track's chain is not linked yet.
///
/// Reading the level takes the queue's lock. Its streaming threads release that
/// lock while they wait on a full queue or push downstream, so a stalled muxer
/// cannot block the watchdog here.
fn queued_buffers(muxer_pad: &gst::Pad) -> Option<u32> {
    let queue = muxer_pad.peer()?.parent_element()?;
    queue
        .has_property("current-level-buffers")
        .then(|| queue.property::<u32>("current-level-buffers"))
}

/// Which frozen track, if any, is holding the recording up. Each entry is a track's
/// running time and the level of its queue.
///
/// Every track being quiet at the muxer does not mean one of them died: a muxer
/// that stops writing — a stalled disk, slow network storage — freezes every track
/// at once. The queue in front of each pad tells the two apart. A track whose
/// source stopped has handed its last buffers to the muxer, so its queue is empty;
/// a track the muxer is refusing fills its queue. A track is held responsible only
/// when its queue is empty and another track's queue is backed up behind it. All
/// backed up is the muxer itself; all empty is every source stopping together,
/// where no track is waiting on another.
///
/// Among the empty ones, splitmuxsink waits on whichever has carried the recording
/// least far, so that is the one to end — the same choice it is making internally.
fn track_holding_the_recording(tracks: &[(u64, Option<u32>)]) -> Option<usize> {
    let backed_up = tracks.iter().any(|(_, level)| level.is_some_and(|n| n > 0));
    if !backed_up {
        return None;
    }
    tracks
        .iter()
        .enumerate()
        .filter(|(_, (_, level))| *level == Some(0))
        .min_by_key(|(_, (running_ms, _))| *running_ms)
        .map(|(index, _)| index)
}

/// The watchdog loop. Returns once the pipeline is gone or every track has ended.
fn watch_tracks(
    block_id: &str,
    splitmuxsink: gst::glib::WeakRef<gst::Element>,
    tracks: &[WatchedTrack],
    epoch: Instant,
) {
    let timeout = track_stall_timeout();
    let timeout_ms = timeout.as_millis() as u64;
    // A tenth of the timeout at most, so a shortened timeout is still seen in time.
    let poll = TRACK_STALL_POLL.min(timeout / 10);

    // When the last track was ended. Ending one frees the others, but not within a
    // poll interval: without a pause here the whole recording is ended track by
    // track before the first one has taken effect.
    let mut last_end_ms: Option<u64> = None;

    // Whether the current freeze has already been reported as the muxer's own, so
    // a long storage stall logs once rather than on every poll.
    let mut reported_muxer_stall = false;

    loop {
        std::thread::sleep(poll);

        // The pipeline is gone: nothing left to watch.
        if splitmuxsink.upgrade().is_none() {
            return;
        }

        let now_ms = epoch.elapsed().as_millis() as u64;
        let mut live = Vec::with_capacity(tracks.len());
        let mut still_watching = 0usize;

        for track in tracks {
            if track.activity.retired.load(Ordering::Relaxed) {
                continue;
            }
            let Some(input) = track.input.upgrade() else {
                continue;
            };
            still_watching += 1;

            let last_ms = track.activity.last_muxed_ms.load(Ordering::Relaxed);
            if last_ms == 0 {
                continue;
            }
            let queued = track
                .muxer_pad
                .upgrade()
                .and_then(|pad| queued_buffers(&pad));
            live.push((
                track,
                input,
                now_ms.saturating_sub(last_ms),
                track.activity.last_muxed_running_ms.load(Ordering::Relaxed),
                queued,
            ));
        }

        if still_watching == 0 {
            return;
        }

        // The whole recording has to be frozen before anything is ended. One quiet
        // input proves nothing: whichever track stopped, the muxer blocks and every
        // other input backs up behind it within a second, so a machine that is
        // merely overloaded looks exactly the same from any single input.
        let frozen = live.len() > 1
            && !last_end_ms.is_some_and(|t| now_ms.saturating_sub(t) < timeout_ms)
            && live
                .iter()
                .all(|(_, _, quiet_ms, _, _)| *quiet_ms >= timeout_ms);
        if !frozen {
            reported_muxer_stall = false;
            continue;
        }

        let positions: Vec<(u64, Option<u32>)> = live
            .iter()
            .map(|(_, _, _, running_ms, queued)| (*running_ms, *queued))
            .collect();
        let Some(index) = track_holding_the_recording(&positions) else {
            if !reported_muxer_stall && positions.iter().all(|(_, q)| q.is_some_and(|n| n > 0)) {
                warn!(
                    "Recorder {}: nothing muxed for {}s with every track backed up — the muxer or its storage is stalled, so no track is ended",
                    block_id,
                    live.iter().map(|(_, _, quiet_ms, _, _)| *quiet_ms).min().unwrap_or(0) / 1000
                );
                reported_muxer_stall = true;
            }
            continue;
        };
        let (track, input, quiet_ms, running_ms, _) = live.swap_remove(index);
        warn!(
            "Recorder {}: nothing muxed for {}s and {} has run dry at {}ms while another track is backed up — ending that track so the rest of the recording continues",
            block_id,
            quiet_ms / 1000,
            track.label,
            running_ms
        );
        end_stalled_track(&input, &track.activity);
        last_end_ms = Some(now_ms);
    }
}

impl BlockBuilder for RecorderBuilder {
    fn get_external_pads(
        &self,
        properties: &HashMap<String, PropertyValue>,
    ) -> Option<ExternalPads> {
        let container = properties
            .get("container")
            .and_then(|v| {
                if let PropertyValue::String(s) = v {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .unwrap_or(DEFAULT_CONTAINER);

        // TS passthrough mode: single ts_in pad, no demux/remux
        if container == "ts_passthrough" {
            return Some(ExternalPads {
                inputs: vec![ExternalPad {
                    label: Some("TS".to_string()),
                    name: "ts_in".to_string(),
                    media_type: MediaType::Video, // video/mpegts caps
                    internal_element_id: "ts_input".to_string(),
                    internal_pad_name: "sink".to_string(),
                }],
                outputs: vec![],
            });
        }

        let num_video_tracks = properties
            .get("num_video_tracks")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as usize),
                PropertyValue::Int(i) if *i >= 0 => Some(*i as usize),
                _ => None,
            })
            .unwrap_or(DEFAULT_NUM_VIDEO_TRACKS);

        let num_audio_tracks = properties
            .get("num_audio_tracks")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as usize),
                PropertyValue::Int(i) if *i >= 0 => Some(*i as usize),
                _ => None,
            })
            .unwrap_or(DEFAULT_NUM_AUDIO_TRACKS);

        let mut inputs = Vec::new();

        for i in 0..num_video_tracks {
            inputs.push(ExternalPad {
                label: Some(format!("V{}", i)),
                name: format!("video_in_{}", i),
                media_type: MediaType::Video,
                internal_element_id: format!("video_input_{}", i),
                internal_pad_name: "sink".to_string(),
            });
        }

        for i in 0..num_audio_tracks {
            inputs.push(ExternalPad {
                label: Some(format!("A{}", i)),
                name: format!("audio_in_{}", i),
                media_type: MediaType::Audio,
                internal_element_id: format!("audio_input_{}", i),
                internal_pad_name: "sink".to_string(),
            });
        }

        Some(ExternalPads {
            inputs,
            outputs: vec![],
        })
    }

    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        info!("Building Recorder block instance: {}", instance_id);

        // --- Read properties ---
        let media_path = properties
            .get("_media_path")
            .and_then(|v| {
                if let PropertyValue::String(s) = v {
                    Some(s.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "./media".to_string());

        let output_dir = properties
            .get("output_dir")
            .and_then(|v| {
                if let PropertyValue::String(s) = v {
                    Some(s.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| DEFAULT_OUTPUT_DIR.to_string());

        let filename_prefix = properties
            .get("filename_prefix")
            .and_then(|v| {
                if let PropertyValue::String(s) = v {
                    Some(s.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| DEFAULT_FILENAME_PREFIX.to_string());

        let container = properties
            .get("container")
            .and_then(|v| {
                if let PropertyValue::String(s) = v {
                    Some(s.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| DEFAULT_CONTAINER.to_string());

        let max_size_time_secs = properties
            .get("max_size_time_secs")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u),
                PropertyValue::Int(i) if *i >= 0 => Some(*i as u64),
                _ => None,
            })
            .unwrap_or(DEFAULT_MAX_SIZE_TIME_SECS);

        let max_size_bytes = properties
            .get("max_size_mb")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u * 1024 * 1024),
                PropertyValue::Int(i) if *i >= 0 => Some(*i as u64 * 1024 * 1024),
                _ => None,
            })
            .unwrap_or(DEFAULT_MAX_SIZE_BYTES);

        let max_duration_mins = properties
            .get("max_duration_mins")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u),
                PropertyValue::Int(i) if *i >= 0 => Some(*i as u64),
                _ => None,
            })
            .unwrap_or(DEFAULT_MAX_DURATION_MINS);

        // Compact MP4 applies to the mp4 container only; any other container ignores it.
        let compact_mp4 = container == "mp4"
            && properties
                .get("compact_mp4")
                .and_then(|v| match v {
                    PropertyValue::Bool(b) => Some(*b),
                    _ => None,
                })
                .unwrap_or(DEFAULT_COMPACT_MP4);

        let num_video_tracks = properties
            .get("num_video_tracks")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as usize),
                PropertyValue::Int(i) if *i >= 0 => Some(*i as usize),
                _ => None,
            })
            .unwrap_or(DEFAULT_NUM_VIDEO_TRACKS);

        let num_audio_tracks = properties
            .get("num_audio_tracks")
            .and_then(|v| match v {
                PropertyValue::UInt(u) => Some(*u as usize),
                PropertyValue::Int(i) if *i >= 0 => Some(*i as usize),
                _ => None,
            })
            .unwrap_or(DEFAULT_NUM_AUDIO_TRACKS);

        // --- Validate track counts ---
        if num_video_tracks == 0 && num_audio_tracks == 0 {
            return Err(BlockBuildError::InvalidProperty(
                "Recorder: num_video_tracks and num_audio_tracks are both 0 — at least one track is required".to_string(),
            ));
        }

        // --- Validate and build output path ---
        let file_ext = match container.as_str() {
            "mpegts" | "ts" | "ts_passthrough" => "ts",
            "mkv" => "mkv",
            _ => "mp4",
        };

        let output_path = std::path::Path::new(&media_path).join(&output_dir);
        if let Err(e) = std::fs::create_dir_all(&output_path) {
            warn!(
                "Recorder {}: could not create output directory {}: {}",
                instance_id,
                output_path.display(),
                e
            );
        }

        // Include a timestamp in the filename to avoid collisions across recording sessions.
        let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let location = format!(
            "{}/{}_{}_%05d.{}",
            output_path.to_string_lossy(),
            filename_prefix,
            timestamp,
            file_ext
        );
        // Relative path template (relative to media root) — used in download URLs.
        let relative_location = format!(
            "{}/{}_{}_%05d.{}",
            output_dir, filename_prefix, timestamp, file_ext
        );

        info!(
            "Recorder {}: output location template: {}, container: {}, max_size_time: {}s",
            instance_id, location, container, max_size_time_secs
        );

        // --- TS passthrough mode: raw MPEG-TS bytes directly to file ---
        if container == "ts_passthrough" {
            return build_ts_passthrough(
                instance_id,
                &location,
                max_size_time_secs,
                max_size_bytes,
            );
        }

        // --- Create muxer ---
        let mux_id = format!("{}:mux", instance_id);
        let mux = match container.as_str() {
            "mkv" => {
                gst::ElementFactory::make("matroskamux")
                    .name(&mux_id)
                    .build()
                    .map_err(|e| BlockBuildError::ElementCreation(format!("matroskamux: {}", e)))?
                // MKV is inherently streamable — no moov atom problem, no special setup needed.
            }
            "mpegts" | "ts" => {
                let m = gst::ElementFactory::make("mpegtsmux")
                    .name(&mux_id)
                    .build()
                    .map_err(|e| BlockBuildError::ElementCreation(format!("mpegtsmux: {}", e)))?;
                m.set_property("alignment", 7i32);
                m
            }
            "mp4" if compact_mp4 => {
                // Compact MP4 (strom#1626): for a recording that ends with end-of-stream
                // (an offline export). No reserved moov space and no robust muxing, so the
                // file holds no large `free` box; `faststart` puts moov before mdat so it
                // can start playing from a URL. A recording that is killed before EOS is
                // not playable: that is the price, and why this is off by default.
                // Applies to every split file the same way when `max_size_time_secs` is set.
                let m = gst::ElementFactory::make("mp4mux")
                    .name(&mux_id)
                    .build()
                    .map_err(|e| BlockBuildError::ElementCreation(format!("mp4mux: {}", e)))?;
                if m.has_property("faststart") {
                    m.set_property("faststart", true);
                }
                m
            }
            _ => {
                // MP4 (default): use robust muxing so the file is playable even if killed.
                // reserved-max-duration: upper bound on recording duration (12 hours).
                // reserved-moov-update-period: rewrite moov header every 2 seconds.
                let m = gst::ElementFactory::make("mp4mux")
                    .name(&mux_id)
                    .build()
                    .map_err(|e| BlockBuildError::ElementCreation(format!("mp4mux: {}", e)))?;
                let twelve_hours_ns: u64 = 12 * 3600 * 1_000_000_000;
                let two_seconds_ns: u64 = 2 * 1_000_000_000;
                if m.has_property("reserved-max-duration") {
                    m.set_property("reserved-max-duration", twelve_hours_ns);
                }
                if m.has_property("reserved-moov-update-period") {
                    m.set_property("reserved-moov-update-period", two_seconds_ns);
                }
                // With a split length, splitmuxsink lowers the reservation to one
                // split; keep it an hour longer for audio that outlives the video.
                if container == "mp4" && max_size_time_secs > 0 {
                    reservation::keep_reserved_duration(&m, max_size_time_secs);
                }
                m
            }
        };

        // --- Create splitmuxsink ---
        let sink_id = format!("{}:splitmuxsink", instance_id);
        let splitmuxsink = gst::ElementFactory::make("splitmuxsink")
            .name(&sink_id)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("splitmuxsink: {}", e)))?;

        prepare_idle_recording_sink(&splitmuxsink);
        absorb_recording_sink_async_start(&splitmuxsink);

        splitmuxsink.set_property("location", &location);
        splitmuxsink.set_property("muxer", &mux);

        if max_size_time_secs > 0 {
            let max_ns = max_size_time_secs * 1_000_000_000u64;
            splitmuxsink.set_property("max-size-time", max_ns);
        }

        if max_size_bytes > 0 {
            splitmuxsink.set_property("max-size-bytes", max_size_bytes);
        }

        // Enable robust muxing for MP4: splitmuxsink periodically updates the muxer's
        // reserved moov header, keeping the file playable if the pipeline is killed.
        // Not needed for MKV or MPEG-TS (inherently robust).
        // Note: use-robust-muxing and async-finalize are mutually exclusive.
        // Compact MP4 leaves it off: robust muxing is what needs the reservation.
        if container == "mp4" && !compact_mp4 && splitmuxsink.has_property("use-robust-muxing") {
            splitmuxsink.set_property("use-robust-muxing", true);
        }

        let mut elements: Vec<(String, gst::Element)> =
            vec![(sink_id.clone(), splitmuxsink.clone())];

        // --- splitmuxsink sink pads: requested at pipeline start, connected tracks only ---
        //
        // splitmuxsink releases a GOP only once every requested pad has reached the next
        // GOP, so a pad that is never fed stalls the recording. An unconnected track must
        // not get one.
        //
        // The element-setup hook at the end of this function requests them: it runs after
        // the flow has linked every block but before the pipeline leaves NULL, so
        // connectivity is known and the muxer has not started. Requesting from the caps
        // probes instead loses a race — the muxer starts on the first track's data, after
        // which mp4mux refuses the second pad and matroskamux drops its data. Requesting
        // up front also keeps the reference stream on the primary video pad.
        //
        // Templates: video (first connected video), video_aux_%u (the rest), audio_%u.

        // Pad name per track, filled in by that hook. Empty means unconnected, no pad.
        let mut video_pad_cells: Vec<Arc<OnceLock<String>>> = Vec::new();
        let mut audio_pad_cells: Vec<Arc<OnceLock<String>>> = Vec::new();
        let mut video_input_weaks: Vec<gst::glib::WeakRef<gst::Element>> = Vec::new();
        let mut audio_input_weaks: Vec<gst::glib::WeakRef<gst::Element>> = Vec::new();

        // Track liveness, for the stall watchdog the setup hook starts.
        let stall_epoch = Instant::now();
        let mut video_activities: Vec<Arc<TrackActivity>> = Vec::new();
        let mut audio_activities: Vec<Arc<TrackActivity>> = Vec::new();

        // The tracks holding a muxer pad, filled in by the hook that requests
        // them, and the refused ones left for the stop to end.
        let connected_tracks: Arc<OnceLock<Vec<Arc<TrackActivity>>>> = Arc::default();
        let held_tracks: HeldTracks = Arc::default();
        {
            let held_tracks = Arc::clone(&held_tracks);
            let splitmuxsink_weak = splitmuxsink.downgrade();
            ctx.register_stop_drain(Box::new(move || {
                if let Some(splitmuxsink) = splitmuxsink_weak.upgrade() {
                    finish_held_tracks(&held_tracks, &splitmuxsink);
                }
            }));
        }

        // --- Create video input chains ---
        for vi in 0..num_video_tracks {
            let video_input_id = format!("{}:video_input_{}", instance_id, vi);
            let video_input = branch_guard_input(&video_input_id)?;

            let parser_inserted = Arc::new(AtomicBool::new(false));
            let splitmuxsink_weak = splitmuxsink.downgrade();
            let instance_id_clone = instance_id.to_string();

            let pad_name_cell: Arc<OnceLock<String>> = Arc::new(OnceLock::new());
            video_pad_cells.push(Arc::clone(&pad_name_cell));
            video_input_weaks.push(video_input.downgrade());

            // Use a pad probe on the branch guard src pad to detect caps and insert parser
            let src_pad = video_input.static_pad("src").ok_or_else(|| {
                BlockBuildError::ElementCreation("video branch guard has no src pad".to_string())
            })?;
            let sink_pad_for_drops = video_input.static_pad("sink").ok_or_else(|| {
                BlockBuildError::ElementCreation("video branch guard has no sink pad".to_string())
            })?;

            let activity = Arc::new(TrackActivity {
                last_muxed_ms: AtomicU64::new(0),
                last_muxed_running_ms: AtomicU64::new(0),
                running_time_offset_ns: AtomicI64::new(0),
                retired: AtomicBool::new(false),
            });
            add_retired_input_probe(&sink_pad_for_drops, &activity);
            // The parser linked behind the input refuses a codec it was not built
            // for, in the ACCEPT_CAPS query, before any caps event arrives: upstream
            // would fail with not-negotiated. Answer the queries here, and refuse a
            // codec change with a message when its caps arrive (#931).
            accept_any_caps(&sink_pad_for_drops);
            let refused_activity = Arc::clone(&activity);
            let connected = Arc::clone(&connected_tracks);
            let held = Arc::clone(&held_tracks);
            refuse_video_codec_change(
                &video_input,
                BLOCK_NAME,
                &format!("video track {}", vi),
                move |input| end_refused_track(input, &refused_activity, &connected, &held),
            );
            let probe_activity = Arc::clone(&activity);
            video_activities.push(activity);

            src_pad.add_probe(
                gst::PadProbeType::EVENT_DOWNSTREAM,
                move |pad, probe_info| {
                    let event = match probe_info.data.as_ref() {
                        Some(gst::PadProbeData::Event(e)) => e,
                        _ => return gst::PadProbeReturn::Ok,
                    };

                    if event.type_() != gst::EventType::Caps {
                        return gst::PadProbeReturn::Ok;
                    }

                    if parser_inserted.swap(true, Ordering::SeqCst) {
                        return gst::PadProbeReturn::Ok;
                    }

                    let caps = match event.view() {
                        gst::EventView::Caps(c) => c.caps().to_owned(),
                        _ => return gst::PadProbeReturn::Ok,
                    };

                    let structure = match caps.structure(0) {
                        Some(s) => s,
                        None => {
                            error!("Recorder {}: no structure in video caps", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let caps_name = structure.name().to_string();
                    debug!("Recorder {}: video caps detected: {}", instance_id_clone, caps_name);

                    let splitmuxsink = match splitmuxsink_weak.upgrade() {
                        Some(e) => e,
                        None => {
                            error!("Recorder {}: splitmuxsink element no longer exists", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    // Empty cell: this track was unconnected at build time, so it has no pad.
                    let sink_pad = match pad_name_cell.get().and_then(|n| splitmuxsink.static_pad(n)) {
                        Some(p) => p,
                        None => {
                            warn!(
                                "Recorder {}: video track {} is carrying data but was not connected when the pipeline was built, so it has no splitmuxsink pad and will not be recorded",
                                instance_id_clone, vi
                            );
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    // Every path that gives up below must hand the pad back, or splitmuxsink
                    // waits on it forever and the recording stalls. Retiring the track with
                    // it takes it off the stall watchdog, which has nothing left to end, and
                    // drops the buffers that would otherwise be pushed into the dead branch.
                    let give_pad_back = || {
                        probe_activity.retired.store(true, Ordering::SeqCst);
                        splitmuxsink.release_request_pad(&sink_pad)
                    };

                    let (parser_factory, config_interval) = if caps_name == "video/x-h264" {
                        ("h264parse", -1i32)
                    } else if caps_name == "video/x-h265" {
                        ("h265parse", -1i32)
                    } else {
                        give_pad_back();
                        if let Some(input) = pad.parent_element() {
                            refuse_input(
                                &input,
                                &video_refusal(BLOCK_NAME, "H.264 or H.265", &caps_name),
                            );
                        }
                        return gst::PadProbeReturn::Ok;
                    };

                    let bin = match splitmuxsink.parent().and_then(|p| p.downcast::<gst::Bin>().ok()) {
                        Some(b) => b,
                        None => {
                            error!("Recorder {}: splitmuxsink has no Bin parent", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let parser_name = format!("{}:video_{}_parser", instance_id_clone, vi);
                    let parser = match gst::ElementFactory::make(parser_factory)
                        .name(&parser_name)
                        .build()
                    {
                        Ok(p) => p,
                        Err(e) => {
                            error!("Recorder {}: failed to create {}: {}", instance_id_clone, parser_factory, e);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    // config-interval=-1 inserts SPS/PPS before every keyframe
                    if parser.has_property("config-interval") {
                        parser.set_property("config-interval", config_interval);
                    }

                    if let Err(e) = bin.add(&parser) {
                        error!("Recorder {}: failed to add parser to bin: {}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    if let Err(e) = parser.sync_state_with_parent() {
                        error!("Recorder {}: failed to sync parser state: {}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }

                    let parser_sink = match parser.static_pad("sink") {
                        Some(p) => p,
                        None => {
                            error!("Recorder {}: parser has no sink pad", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };
                    let parser_src = match parser.static_pad("src") {
                        Some(p) => p,
                        None => {
                            error!("Recorder {}: parser has no src pad", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    // Each splitmuxsink sink pad needs its own streaming thread. splitmuxsink
                    // blocks one input pad while waiting for the others to reach the next GOP
                    // boundary, so if two pads are fed by a single upstream streaming task (for
                    // example tsdemux in passthrough mode) the blocked pad holds the only thread
                    // that could unblock it and the pipeline deadlocks. Default properties: the
                    // only requirement here is thread decoupling.
                    let queue_name = format!("{}:video_{}_queue", instance_id_clone, vi);
                    let queue = match gst::ElementFactory::make("queue").name(&queue_name).build() {
                        Ok(q) => q,
                        Err(e) => {
                            error!("Recorder {}: failed to create video queue: {}", instance_id_clone, e);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };
                    if let Err(e) = bin.add(&queue) {
                        error!("Recorder {}: failed to add video queue to bin: {}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    // Linked from a pad probe while the pipeline is already running, so the new
                    // element's state has to be synced explicitly.
                    if let Err(e) = queue.sync_state_with_parent() {
                        error!("Recorder {}: failed to sync video queue state: {}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    let queue_sink = match queue.static_pad("sink") {
                        Some(p) => p,
                        None => {
                            error!("Recorder {}: video queue has no sink pad", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };
                    let queue_src = match queue.static_pad("src") {
                        Some(p) => p,
                        None => {
                            error!("Recorder {}: video queue has no src pad", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    if let Err(e) = pad.link(&parser_sink) {
                        error!("Recorder {}: failed to link branch guard to parser: {:?}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    if let Err(e) = parser_src.link(&queue_sink) {
                        error!("Recorder {}: failed to link parser to video queue: {:?}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    activate_recording_sink(&splitmuxsink, &instance_id_clone);

                    if let Err(e) = queue_src.link(&sink_pad) {
                        error!("Recorder {}: failed to link video queue to splitmuxsink: {:?}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }

                    info!("Recorder {}: video chain linked: branch guard -> {} -> queue -> splitmuxsink", instance_id_clone, parser_factory);
                    gst::PadProbeReturn::Ok
                },
            );

            elements.push((video_input_id, video_input));
        }

        // --- Create audio input chains ---
        for i in 0..num_audio_tracks {
            let audio_input_id = format!("{}:audio_input_{}", instance_id, i);
            let audio_input = branch_guard_input(&audio_input_id)?;

            let parser_inserted = Arc::new(AtomicBool::new(false));
            let splitmuxsink_weak = splitmuxsink.downgrade();
            let instance_id_clone = instance_id.to_string();

            let pad_name_cell: Arc<OnceLock<String>> = Arc::new(OnceLock::new());
            audio_pad_cells.push(Arc::clone(&pad_name_cell));
            audio_input_weaks.push(audio_input.downgrade());

            let src_pad = audio_input.static_pad("src").ok_or_else(|| {
                BlockBuildError::ElementCreation(format!("audio_{} branch guard has no src pad", i))
            })?;
            let sink_pad_for_drops = audio_input.static_pad("sink").ok_or_else(|| {
                BlockBuildError::ElementCreation(format!(
                    "audio_{} branch guard has no sink pad",
                    i
                ))
            })?;

            let activity = Arc::new(TrackActivity {
                last_muxed_ms: AtomicU64::new(0),
                last_muxed_running_ms: AtomicU64::new(0),
                running_time_offset_ns: AtomicI64::new(0),
                retired: AtomicBool::new(false),
            });
            add_retired_input_probe(&sink_pad_for_drops, &activity);
            let probe_activity = Arc::clone(&activity);
            audio_activities.push(activity);

            src_pad.add_probe(
                gst::PadProbeType::EVENT_DOWNSTREAM,
                move |pad, probe_info| {
                    let event = match probe_info.data.as_ref() {
                        Some(gst::PadProbeData::Event(e)) => e,
                        _ => return gst::PadProbeReturn::Ok,
                    };

                    if event.type_() != gst::EventType::Caps {
                        return gst::PadProbeReturn::Ok;
                    }

                    if parser_inserted.swap(true, Ordering::SeqCst) {
                        return gst::PadProbeReturn::Ok;
                    }

                    let caps = match event.view() {
                        gst::EventView::Caps(c) => c.caps().to_owned(),
                        _ => return gst::PadProbeReturn::Ok,
                    };

                    let structure = match caps.structure(0) {
                        Some(s) => s,
                        None => {
                            error!("Recorder {}: no structure in audio_{} caps", instance_id_clone, i);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let caps_name = structure.name().to_string();
                    let mpegversion = structure.get::<i32>("mpegversion").unwrap_or(0);
                    debug!("Recorder {}: audio_{} caps detected: {}", instance_id_clone, i, caps_name);

                    let splitmuxsink = match splitmuxsink_weak.upgrade() {
                        Some(e) => e,
                        None => {
                            error!("Recorder {}: splitmuxsink element no longer exists", instance_id_clone);
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    // Empty cell: this track was unconnected at build time, so it has no pad.
                    let sink_pad = match pad_name_cell.get().and_then(|n| splitmuxsink.static_pad(n)) {
                        Some(p) => p,
                        None => {
                            warn!(
                                "Recorder {}: audio track {} is carrying data but was not connected when the pipeline was built, so it has no splitmuxsink pad and will not be recorded",
                                instance_id_clone, i
                            );
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    // Every path that gives up below must hand the pad back, or splitmuxsink
                    // waits on it forever and the recording stalls. Retiring the track with
                    // it takes it off the stall watchdog, which has nothing left to end, and
                    // drops the buffers that would otherwise be pushed into the dead branch.
                    let give_pad_back = || {
                        probe_activity.retired.store(true, Ordering::SeqCst);
                        splitmuxsink.release_request_pad(&sink_pad)
                    };

                    // Only accept pre-encoded audio. Raw audio requires an encoder before
                    // the recorder, so raw falls through to the refusal below.
                    let parser_factory = match caps_name.as_str() {
                        "audio/mpeg" if mpegversion == 1 => Some("mpegaudioparse"),
                        "audio/mpeg" => Some("aacparse"), // mpegversion 2 or 4
                        "audio/x-ac3" => Some("ac3parse"),
                        "audio/x-dts" => Some("dcaparse"),
                        "audio/x-opus" => Some("opusparse"),
                        other => {
                            give_pad_back();
                            if let Some(input) = pad.parent_element() {
                                refuse_input(
                                    &input,
                                    &audio_refusal(BLOCK_NAME, "AAC, MP3, AC-3, DTS or Opus", other),
                                );
                            }
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    let bin = match splitmuxsink.parent().and_then(|p| p.downcast::<gst::Bin>().ok()) {
                        Some(b) => b,
                        None => {
                            error!("Recorder {}: splitmuxsink has no Bin parent", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    // parser_factory is always Some here (unknown codecs returned early above)
                    let factory = parser_factory.unwrap();
                    let parser_name = format!("{}:audio_{}_parser", instance_id_clone, i);
                    let parser = match gst::ElementFactory::make(factory)
                        .name(&parser_name)
                        .build()
                    {
                        Ok(p) => p,
                        Err(e) => {
                            error!("Recorder {}: failed to create {}: {}", instance_id_clone, factory, e);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    if let Err(e) = bin.add(&parser) {
                        error!("Recorder {}: failed to add audio parser: {}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    if let Err(e) = parser.sync_state_with_parent() {
                        error!("Recorder {}: failed to sync audio parser state: {}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    let parser_sink = match parser.static_pad("sink") {
                        Some(p) => p,
                        None => {
                            error!("Recorder {}: audio parser has no sink pad", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };
                    let parser_src = match parser.static_pad("src") {
                        Some(p) => p,
                        None => {
                            error!("Recorder {}: audio parser has no src pad", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    // See the video leg: one queue per splitmuxsink sink pad, so the pads do not
                    // block each other on a shared upstream streaming thread. Default properties.
                    let queue_name = format!("{}:audio_{}_queue", instance_id_clone, i);
                    let queue = match gst::ElementFactory::make("queue").name(&queue_name).build() {
                        Ok(q) => q,
                        Err(e) => {
                            error!("Recorder {}: failed to create audio queue: {}", instance_id_clone, e);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };
                    if let Err(e) = bin.add(&queue) {
                        error!("Recorder {}: failed to add audio queue to bin: {}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    // Linked from a pad probe while the pipeline is already running, so the new
                    // element's state has to be synced explicitly.
                    if let Err(e) = queue.sync_state_with_parent() {
                        error!("Recorder {}: failed to sync audio queue state: {}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    let queue_sink = match queue.static_pad("sink") {
                        Some(p) => p,
                        None => {
                            error!("Recorder {}: audio queue has no sink pad", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };
                    let queue_src = match queue.static_pad("src") {
                        Some(p) => p,
                        None => {
                            error!("Recorder {}: audio queue has no src pad", instance_id_clone);
                            give_pad_back();
                            return gst::PadProbeReturn::Ok;
                        }
                    };

                    if let Err(e) = pad.link(&parser_sink) {
                        error!("Recorder {}: failed to link branch guard to audio parser: {:?}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    if let Err(e) = parser_src.link(&queue_sink) {
                        error!("Recorder {}: failed to link audio parser to audio queue: {:?}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }
                    activate_recording_sink(&splitmuxsink, &instance_id_clone);

                    if let Err(e) = queue_src.link(&sink_pad) {
                        error!("Recorder {}: failed to link audio queue to splitmuxsink: {:?}", instance_id_clone, e);
                        give_pad_back();
                        return gst::PadProbeReturn::Ok;
                    }

                    info!("Recorder {}: audio_{} chain linked: branch guard -> parser -> queue -> splitmuxsink", instance_id_clone, i);

                    gst::PadProbeReturn::Ok
                },
            );

            elements.push((audio_input_id, audio_input));
        }

        info!(
            "Recorder {}: built with {} video track(s), {} audio track(s), container: {}",
            instance_id, num_video_tracks, num_audio_tracks, container
        );

        // Request the sink pads — see the note above the input chains.
        {
            let splitmuxsink_weak = splitmuxsink.downgrade();
            let block_id = instance_id.to_string();
            let link_targets = ctx.flow_link_targets();
            ctx.register_element_setup(Box::new(move |_flow_id, _events| {
                let Some(splitmuxsink) = splitmuxsink_weak.upgrade() else {
                    return;
                };

                // First connected video track takes the primary pad, so splitmuxsink splits
                // on its keyframes; the rest take video_aux. splitmuxsink names video pads
                // itself, so record what it handed back, not what we asked for.
                let mut have_primary_video = false;
                let mut watched: Vec<WatchedTrack> = Vec::new();
                for (vi, ((input, cell), activity)) in video_input_weaks
                    .iter()
                    .zip(video_pad_cells.iter())
                    .zip(video_activities.iter())
                    .enumerate()
                {
                    if !input_is_connected(input, &link_targets) {
                        info!(
                            "Recorder {}: video track {} is not connected — requesting no splitmuxsink pad for it",
                            block_id, vi
                        );
                        continue;
                    }
                    let requested = if !have_primary_video {
                        splitmuxsink.request_pad_simple("video")
                    } else {
                        splitmuxsink
                            .pad_template("video_aux_%u")
                            .and_then(|tmpl| splitmuxsink.request_pad(&tmpl, None, None))
                    };
                    match requested {
                        Some(pad) => {
                            have_primary_video = true;
                            debug!(
                                "Recorder {}: requested splitmuxsink pad {} for video track {}",
                                block_id,
                                pad.name(),
                                vi
                            );
                            let _ = cell.set(pad.name().to_string());
                            add_muxer_intake_probe(&pad, activity, stall_epoch);
                            watched.push(WatchedTrack {
                                label: format!("video {}", vi),
                                input: input.clone(),
                                muxer_pad: pad.downgrade(),
                                activity: Arc::clone(activity),
                            });
                        }
                        None => error!(
                            "Recorder {}: splitmuxsink refused a sink pad for video track {} — that track will not be recorded",
                            block_id, vi
                        ),
                    }
                }

                for (i, ((input, cell), activity)) in audio_input_weaks
                    .iter()
                    .zip(audio_pad_cells.iter())
                    .zip(audio_activities.iter())
                    .enumerate()
                {
                    if !input_is_connected(input, &link_targets) {
                        info!(
                            "Recorder {}: audio track {} is not connected — requesting no splitmuxsink pad for it",
                            block_id, i
                        );
                        continue;
                    }
                    // audio_N keeps track order on the input index. mp4mux and matroskamux
                    // honour the name; mpegtsmux falls back to sink_%d.
                    let requested_name = format!("audio_{}", i);
                    let requested = splitmuxsink.pad_template("audio_%u").and_then(|tmpl| {
                        splitmuxsink.request_pad(&tmpl, Some(requested_name.as_str()), None)
                    });
                    match requested {
                        Some(pad) => {
                            debug!(
                                "Recorder {}: requested splitmuxsink pad {} for audio track {}",
                                block_id,
                                pad.name(),
                                i
                            );
                            let _ = cell.set(pad.name().to_string());
                            add_muxer_intake_probe(&pad, activity, stall_epoch);
                            watched.push(WatchedTrack {
                                label: format!("audio {}", i),
                                input: input.clone(),
                                muxer_pad: pad.downgrade(),
                                activity: Arc::clone(activity),
                            });
                        }
                        None => error!(
                            "Recorder {}: splitmuxsink refused a sink pad for audio track {} — that track will not be recorded",
                            block_id, i
                        ),
                    }
                }

                // Set once: the setup hook runs once, before the pipeline
                // leaves NULL.
                let _ = connected_tracks
                    .set(watched.iter().map(|t| Arc::clone(&t.activity)).collect());

                // Every pad requested above is one the muxer will wait for. Watch
                // exactly those.
                spawn_track_stall_watchdog(&block_id, &splitmuxsink, watched, stall_epoch);
            }));
        }

        // Register element setup to connect format-location signal at pipeline start.
        // The signal fires each time splitmuxsink opens a new file, giving us the actual filename.
        // Also starts the auto-stop timer if max_duration_mins > 0.
        let splitmuxsink_for_signal = splitmuxsink.clone();
        let location_template = location.clone();
        let relative_location_template = relative_location.clone();
        let block_id_for_signal = instance_id.to_string();
        ctx.register_element_setup(Box::new(move |flow_id, events| {
            let events_clone = events.clone();
            let block_id_clone = block_id_for_signal.clone();
            let location_clone = location_template.clone();
            let relative_location_clone = relative_location_template.clone();
            splitmuxsink_for_signal.connect("format-location", false, move |args| {
                let index = args[1].get::<u32>().unwrap_or(0);
                // Reproduce the filename that splitmuxsink uses (same %05d format)
                let filename = location_clone.replace("%05d", &format!("{:05}", index));
                let relative_path =
                    relative_location_clone.replace("%05d", &format!("{:05}", index));
                debug!(
                    "Recorder {}: writing file index {}: {}",
                    block_id_clone, index, filename
                );
                events_clone.broadcast(strom_types::StromEvent::RecorderFileChanged {
                    flow_id,
                    block_id: block_id_clone.clone(),
                    filename: relative_path,
                    start_running_time_ns: None,
                    start_utc_us: None,
                });
                // Return the filename — the signal requires a gchararray return value
                Some(filename.to_value())
            });

            if max_duration_mins > 0 {
                let events_for_timer = events.clone();
                let block_id_for_timer = block_id_for_signal.clone();
                info!(
                    "Recorder {}: auto-stop scheduled after {} minute(s)",
                    block_id_for_signal, max_duration_mins
                );
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(max_duration_mins * 60))
                        .await;
                    info!(
                        "Recorder {}: max duration reached, requesting flow stop",
                        block_id_for_timer
                    );
                    events_for_timer.broadcast(strom_types::StromEvent::RecorderAutoStop {
                        flow_id,
                        block_id: block_id_for_timer,
                    });
                });
            }
        }));

        Ok(BlockBuildResult {
            elements,
            internal_links: vec![],
            bus_message_handler: None,
            pad_properties: HashMap::new(),
        })
    }
}

/// Build a TS passthrough pipeline: branch guard -> multifilesink.
///
/// The raw MPEG-TS bitstream is written directly to file without any demux/remux.
/// Uses multifilesink for optional size/time-based file rotation.
pub(crate) fn build_ts_passthrough(
    instance_id: &str,
    location: &str,
    max_size_time_secs: u64,
    max_size_bytes: u64,
) -> Result<BlockBuildResult, BlockBuildError> {
    let input_id = format!("{}:ts_input", instance_id);
    let sink_id = format!("{}:multifilesink", instance_id);

    let ts_input = branch_guard_input(&input_id)?;

    let multifilesink = gst::ElementFactory::make("multifilesink")
        .name(&sink_id)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("multifilesink: {}", e)))?;

    prepare_idle_recording_sink(&multifilesink);

    multifilesink.set_property("location", location);
    // `next-file` is an enum: set it by nick, as `set_property` with an integer
    // panics (#1684). Its default, `buffer`, writes one file per buffer, so
    // every case sets it (#1685).
    if max_size_bytes > 0 {
        multifilesink.set_property_from_str("next-file", "max-size");
        multifilesink.set_property("max-file-size", max_size_bytes);
    } else if max_size_time_secs > 0 {
        let max_ns = max_size_time_secs * 1_000_000_000u64;
        multifilesink.set_property_from_str("next-file", "max-duration");
        multifilesink.set_property("max-file-duration", max_ns);
    } else {
        // No limit: `max-size` with a size no recording reaches. It splits on
        // nothing else, a DISCONT included. Not `filesink`, which truncates
        // the file on a flush.
        multifilesink.set_property_from_str("next-file", "max-size");
        multifilesink.set_property("max-file-size", u64::MAX);
    }
    // sync=false: don't block on clock, write as fast as data arrives
    multifilesink.set_property("sync", false);

    // One caps probe, not one per track: this path has a single static input, so
    // the first caps to reach it is the only signal that data is coming. Until
    // then the sink stays locked in NULL and cannot stall the pipeline's preroll.
    //
    // The link is made here rather than declared, as the splitmuxsink path does.
    // A pad linked to a sink sitting in NULL loses stream-start and segment, which
    // are pushed before caps and dropped by the inactive peer; GStreamer replays
    // sticky events only on link, so linking after activation is what delivers them.
    let src_pad = ts_input.static_pad("src").ok_or_else(|| {
        BlockBuildError::ElementCreation("ts_input branch guard has no src pad".to_string())
    })?;
    let sink_weak = multifilesink.downgrade();
    let activated = AtomicBool::new(false);
    let activate_instance_id = instance_id.to_string();
    src_pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
        let Some(gst::PadProbeData::Event(event)) = &info.data else {
            return gst::PadProbeReturn::Ok;
        };
        if event.type_() != gst::EventType::Caps {
            return gst::PadProbeReturn::Ok;
        }
        if activated.swap(true, Ordering::SeqCst) {
            return gst::PadProbeReturn::Ok;
        }
        let Some(sink) = sink_weak.upgrade() else {
            return gst::PadProbeReturn::Ok;
        };
        activate_recording_sink(&sink, &activate_instance_id);

        let sink_pad = match sink.static_pad("sink") {
            Some(p) => p,
            None => {
                error!(
                    "Recorder {}: multifilesink has no sink pad",
                    activate_instance_id
                );
                return gst::PadProbeReturn::Ok;
            }
        };
        if let Err(e) = pad.link(&sink_pad) {
            error!(
                "Recorder {}: failed to link ts_input to multifilesink: {:?}",
                activate_instance_id, e
            );
        }
        gst::PadProbeReturn::Ok
    });

    let elements = vec![
        (input_id.clone(), ts_input.clone()),
        (sink_id.clone(), multifilesink.clone()),
    ];

    info!(
        "Recorder {}: TS passthrough mode, writing to: {}",
        instance_id, location
    );

    Ok(BlockBuildResult {
        elements,
        internal_links: vec![],
        bus_message_handler: None,
        pad_properties: HashMap::new(),
    })
}

/// Get Recorder block definitions.
pub fn get_blocks() -> Vec<BlockDefinition> {
    vec![recorder_definition()]
}

fn recorder_definition() -> BlockDefinition {
    BlockDefinition {
        id: "builtin.recorder".to_string(),
        name: BLOCK_NAME.to_string(),
        description: "Records audio/video streams to file. Supports MP4, MKV, and MPEG-TS containers with optional time/size-based file splitting.".to_string(),
        category: "Outputs".to_string(),
        exposed_properties: vec![
            ExposedProperty {
                name: "num_video_tracks".to_string(),
                label: "Video Tracks".to_string(),
                description: "Number of video input tracks (0 = audio only, 1 = normal, 2+ = multi-video)".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(1)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "num_video_tracks".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "num_audio_tracks".to_string(),
                label: "Audio Tracks".to_string(),
                description: "Number of audio input tracks (0 = video only, 1 = normal, 2+ = multi-audio)".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(1)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "num_audio_tracks".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "container".to_string(),
                label: "Container Format".to_string(),
                description: "Output container format".to_string(),
                property_type: PropertyType::Enum {
                    values: vec![
                        EnumValue { value: "mp4".to_string(), label: Some("MP4".to_string()), visible_when: None },
                        EnumValue { value: "mkv".to_string(), label: Some("MKV (Matroska)".to_string()), visible_when: None },
                        EnumValue { value: "mpegts".to_string(), label: Some("MPEG-TS (remux)".to_string()), visible_when: None },
                        EnumValue { value: "ts_passthrough".to_string(), label: Some("MPEG-TS (passthrough)".to_string()), visible_when: None },
                    ],
                },
                default_value: Some(PropertyValue::String("mp4".to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "container".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "output_dir".to_string(),
                label: "Output Directory".to_string(),
                description: "Subdirectory within the media folder where recordings are saved".to_string(),
                property_type: PropertyType::String,
                default_value: Some(PropertyValue::String(DEFAULT_OUTPUT_DIR.to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "output_dir".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "filename_prefix".to_string(),
                label: "Filename Prefix".to_string(),
                description: "Prefix for output filenames (e.g. \"recording\" -> recording_00001.mp4)".to_string(),
                property_type: PropertyType::String,
                default_value: Some(PropertyValue::String(DEFAULT_FILENAME_PREFIX.to_string())),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "filename_prefix".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "max_size_time_secs".to_string(),
                label: "Max Segment Duration (s)".to_string(),
                description: "Split recording into segments of this many seconds. 0 = no splitting.".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(0)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "max_size_time_secs".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "max_size_mb".to_string(),
                label: "Max Segment Size (MB)".to_string(),
                description: "Split recording when file reaches this size in megabytes. 0 = no limit.".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(0)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "max_size_mb".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
            ExposedProperty {
                name: "compact_mp4".to_string(),
                label: "Compact MP4 (for recordings that end normally)".to_string(),
                description: "MP4 only. Header at the start, no reserved space, for recordings that end normally (offline export). A killed recording is not playable.".to_string(),
                property_type: PropertyType::Bool,
                default_value: Some(PropertyValue::Bool(DEFAULT_COMPACT_MP4)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "compact_mp4".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: Some(PropertyCondition::one_of_strings("container", &["mp4"])),
            },
            ExposedProperty {
                name: "max_duration_mins".to_string(),
                label: "Auto-stop After (min)".to_string(),
                description: "Stop the flow automatically after this many minutes of recording. 0 = disabled.".to_string(),
                property_type: PropertyType::Int,
                default_value: Some(PropertyValue::Int(0)),
                mapping: PropertyMapping {
                    element_id: "_block".to_string(),
                    property_name: "max_duration_mins".to_string(),
                    transform: None,
                },
                live: false,
                persist: None,
                visible_when: None,
            },
        ],
        external_pads: ExternalPads {
            inputs: vec![
                ExternalPad {
                    label: Some("V0".to_string()),
                    name: "video_in_0".to_string(),
                    media_type: MediaType::Video,
                    internal_element_id: "video_input_0".to_string(),
                    internal_pad_name: "sink".to_string(),
                },
                ExternalPad {
                    label: Some("A0".to_string()),
                    name: "audio_in_0".to_string(),
                    media_type: MediaType::Audio,
                    internal_element_id: "audio_input_0".to_string(),
                    internal_pad_name: "sink".to_string(),
                },
            ],
            outputs: vec![],
        },
        built_in: true,
        ui_metadata: Some(BlockUIMetadata {
            icon: None,
            width: Some(3.0),
            height: Some(2.5),
            ..Default::default()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_activity() -> TrackActivity {
        TrackActivity {
            last_muxed_ms: AtomicU64::new(0),
            last_muxed_running_ms: AtomicU64::new(0),
            running_time_offset_ns: AtomicI64::new(0),
            retired: AtomicBool::new(false),
        }
    }

    /// A track that stopped: its queue has drained while the one the muxer is
    /// refusing has filled up.
    #[test]
    fn a_drained_track_behind_a_backed_up_one_is_ended() {
        assert_eq!(
            track_holding_the_recording(&[(9_000, Some(40)), (7_000, Some(0))]),
            Some(1)
        );
    }

    /// The muxer or its storage stopped, so every queue is backed up. Ending the
    /// track furthest behind would lose it for the rest of the recording and
    /// rescue nothing.
    #[test]
    fn a_muxer_that_stalls_for_every_track_ends_none() {
        assert_eq!(
            track_holding_the_recording(&[(9_000, Some(40)), (7_000, Some(12))]),
            None
        );
    }

    /// Every source stopped together: nothing is waiting on anything.
    #[test]
    fn tracks_that_stop_together_are_left_alone() {
        assert_eq!(
            track_holding_the_recording(&[(9_000, Some(0)), (7_000, Some(0))]),
            None
        );
    }

    /// Of two drained tracks, the one splitmuxsink is waiting on is the one that
    /// has carried the recording least far. A track whose queue could not be read
    /// is never the one ended.
    #[test]
    fn of_several_drained_tracks_the_furthest_behind_is_ended() {
        assert_eq!(
            track_holding_the_recording(&[
                (9_000, Some(40)),
                (8_000, Some(0)),
                (6_000, None),
                (7_000, Some(0)),
            ]),
            Some(3)
        );
    }

    /// Ending a track must not take the rest of the seat with it.
    ///
    /// A WHIP seat's media leaves one tee for the recorder, the vision mixer, the
    /// audio mixer and the return router. A retired branch that answers upstream
    /// with a flow error stops the encoder feeding it, and the seat then goes
    /// silent for the whole flow until it is restarted. It has to swallow what
    /// arrives and answer OK instead.
    ///
    /// Both halves matter. Move the drop probe back to the identity's src pad and
    /// the buffer case fails, because `gst_pad_push` reads the EOS flag before it
    /// dispatches probes. Narrow the probe to buffers alone and the event case
    /// fails, which is the half that bites in a real flow: an encoder upstream
    /// emits a sticky TAG event every so often, and `push_sticky` reports a
    /// refused one to the caller as `GST_FLOW_ERROR`.
    #[test]
    fn a_retired_track_still_answers_ok_upstream() {
        gst::init().expect("gstreamer init");
        let pipeline = gst::Pipeline::new();
        let input = gst::ElementFactory::make("identity")
            .build()
            .expect("identity is part of gstreamer core");
        let sink = gst::ElementFactory::make("fakesink")
            .property("async", false)
            .property("sync", false)
            .build()
            .expect("fakesink is part of gstreamer core");
        pipeline.add_many([&input, &sink]).expect("add elements");
        input.link(&sink).expect("link identity to fakesink");

        let sink_pad = input.static_pad("sink").expect("identity has a sink pad");
        let activity = Arc::new(idle_activity());
        add_retired_input_probe(&sink_pad, &activity);

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let _ = pipeline.state(gst::ClockTime::from_seconds(5));

        let push = || sink_pad.chain(gst::Buffer::with_size(16).expect("allocate buffer"));
        assert_eq!(
            push(),
            Ok(gst::FlowSuccess::Ok),
            "the branch takes buffers while the track is live"
        );

        end_stalled_track(&input, &activity);
        assert!(
            activity.retired.load(Ordering::SeqCst),
            "the watchdog ended the track"
        );

        assert_eq!(
            push(),
            Ok(gst::FlowSuccess::Ok),
            "a retired branch has to keep answering OK, or it stops whatever feeds the tee it hangs off"
        );

        let tags = gst::TagList::new();
        assert!(
            sink_pad.send_event(gst::event::Tag::new(tags)),
            "a retired branch has to take events too, not just buffers"
        );
        assert_eq!(
            push(),
            Ok(gst::FlowSuccess::Ok),
            "a sticky event refused by the retired branch turns the next push into a flow error"
        );

        let _ = pipeline.set_state(gst::State::Null);
    }

    #[test]
    fn compact_mp4_is_listed_and_off_by_default() {
        let definition = recorder_definition();
        let property = definition
            .exposed_properties
            .iter()
            .find(|p| p.name == "compact_mp4")
            .expect("the Recorder lists compact_mp4");
        assert!(matches!(property.property_type, PropertyType::Bool));
        assert!(matches!(
            property.default_value,
            Some(PropertyValue::Bool(false))
        ));
    }
}
