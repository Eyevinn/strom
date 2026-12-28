//! Internal pipeline creation and appsink→appsrc bridge.
//!
//! The internal pipeline runs `uridecodebin` (decode mode) or `urisourcebin` (passthrough
//! mode) with `clocksync` for real-time pacing. Appsink callbacks push samples to the
//! corresponding appsrc in the main pipeline.

use super::state::MediaPlayerState;
use super::timing;
use crate::blocks::BlockBuildError;
use crate::events::EventBroadcaster;
use crate::gst::error_text::with_reason;
use crate::gst::{context_forward, rtp_hdrext};
use crate::redact;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use strom_types::{FlowId, PropertyValue, StromEvent};
use tracing::{debug, error, info, warn};

/// Which element decodes in decode mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decoder {
    /// `uridecodebin`, kept as a fallback. HLS and DASH go through the old
    /// `hlsdemux` and `dashdemux`, which rebuild the whole decoder chain on
    /// every quality switch - a hiccup each time.
    Classic,
    /// `uridecodebin3`, the default, with `hlsdemux2` and `dashdemux2`:
    /// quality switches without a rebuild, and buffering of its own. It
    /// decodes only the streams the block has outputs for.
    Decodebin3,
}

impl Decoder {
    /// The `decoder` property's values.
    pub const CLASSIC: &'static str = "classic";
    pub const DECODEBIN3: &'static str = "decodebin3";

    /// decodebin3 unless `classic` is asked for.
    pub fn from_property(value: Option<&str>) -> Self {
        match value {
            Some(Self::CLASSIC) => Decoder::Classic,
            _ => Decoder::Decodebin3,
        }
    }

    fn factory(self) -> &'static str {
        match self {
            Decoder::Classic => "uridecodebin",
            Decoder::Decodebin3 => "uridecodebin3",
        }
    }
}

/// How far the source element reads ahead of playback on a network stream
/// (http(s) files, HLS, DASH). GStreamer's URI bins put no queue between
/// `souphttpsrc` and the demuxer unless `use-buffering` is on, so any dip in
/// download speed stalls playback at once. Local files are not affected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkBuffer {
    /// Encoded media to hold ahead of playback, in memory. 0 leaves the
    /// element's own default: off for `uridecodebin(3)`, 5 s for
    /// `urisourcebin` in passthrough.
    pub read_ahead_s: u64,
}

impl NetworkBuffer {
    pub const DEFAULT_READ_AHEAD_S: u64 = 10;
    /// Read-ahead sits in memory and grows with the bitrate: 120 s of a
    /// 32 Mbit/s file is about 480 MB. More than this is capped.
    pub const MAX_READ_AHEAD_S: u64 = 120;

    /// From the block's `read_ahead_s` property. A negative value means 0,
    /// the element's default.
    pub fn from_properties(properties: &HashMap<String, PropertyValue>) -> Self {
        let read_ahead_s = match properties.get(strom_types::mediaplayer::READ_AHEAD_PROPERTY) {
            Some(PropertyValue::UInt(u)) => *u,
            Some(PropertyValue::Int(i)) => u64::try_from(*i).unwrap_or(0),
            _ => Self::DEFAULT_READ_AHEAD_S,
        };
        if read_ahead_s > Self::MAX_READ_AHEAD_S {
            warn!(
                "Media Player: read-ahead of {} s capped at {} s",
                read_ahead_s,
                Self::MAX_READ_AHEAD_S
            );
        }
        Self {
            read_ahead_s: read_ahead_s.min(Self::MAX_READ_AHEAD_S),
        }
    }

    /// Set on a `uridecodebin`, `uridecodebin3` or `urisourcebin`; all three
    /// share these properties. 0 leaves the element as it is.
    fn apply(self, source: &gst::Element) {
        if self.read_ahead_s == 0 {
            return;
        }
        // At most MAX_READ_AHEAD_S, far inside i64 nanoseconds.
        let ns = gst::ClockTime::from_seconds(self.read_ahead_s).nseconds();
        source.set_property("use-buffering", true);
        source.set_property("buffer-duration", ns as i64);
    }
}

impl Default for NetworkBuffer {
    fn default() -> Self {
        Self {
            read_ahead_s: Self::DEFAULT_READ_AHEAD_S,
        }
    }
}

/// Set while any [`hold_bridge_for_tests`] hold waits, so the bridge looks
/// up holds only then. Only a stinger source's bridge reads it: one relaxed
/// load per sample there, nothing for an ordinary player.
static BRIDGE_HOLDS_ARMED: AtomicBool = AtomicBool::new(false);
/// Pending holds, by player block id and media type, in ms.
static BRIDGE_HOLDS: LazyLock<Mutex<HashMap<(String, String), u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Hold the next sample of stinger player `block_id`'s `media_type` stream ("video"
/// or "audio") for `ms` at the bridge, before it is placed. Lets a test
/// decide which stream of a take reaches the shared timing first; streams
/// let go at the same moment otherwise race.
#[doc(hidden)]
pub fn hold_bridge_for_tests(block_id: &str, media_type: &str, ms: u64) {
    let mut holds = BRIDGE_HOLDS.lock().unwrap_or_else(|p| p.into_inner());
    holds.insert((block_id.to_string(), media_type.to_string()), ms);
    BRIDGE_HOLDS_ARMED.store(true, Ordering::Release);
}

fn wait_out_test_hold(block_id: &str, media_type: &str) {
    let ms = {
        let mut holds = BRIDGE_HOLDS.lock().unwrap_or_else(|p| p.into_inner());
        let ms = holds.remove(&(block_id.to_string(), media_type.to_string()));
        if holds.is_empty() {
            BRIDGE_HOLDS_ARMED.store(false, Ordering::Release);
        }
        ms
    };
    if let Some(ms) = ms {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// Set while any [`stall_next_clip_for_tests`] stall waits, so the bridge
/// looks one up only then: one relaxed load per new chain.
static CLIP_STALLS_ARMED: AtomicBool = AtomicBool::new(false);
/// Stinger players whose next clip delivers no frame, by flow and block id.
static CLIP_STALLS: LazyLock<Mutex<HashSet<(FlowId, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Make the next clip that stinger player `block_id` in `flow` loads deliver
/// no frame: its video stream is dropped before the park clocksync, as when
/// `decodebin3` never lets the stream through (issue #1069). Lets a test
/// check that a cue recovers from a clip that never parks.
#[doc(hidden)]
pub fn stall_next_clip_for_tests(flow: FlowId, block_id: &str) {
    let mut stalls = CLIP_STALLS.lock().unwrap_or_else(|p| p.into_inner());
    stalls.insert((flow, block_id.to_string()));
    CLIP_STALLS_ARMED.store(true, Ordering::Release);
}

fn take_test_stall(flow: FlowId, block_id: &str) -> bool {
    if !CLIP_STALLS_ARMED.load(Ordering::Relaxed) {
        return false;
    }
    let mut stalls = CLIP_STALLS.lock().unwrap_or_else(|p| p.into_inner());
    let taken = stalls.remove(&(flow, block_id.to_string()));
    if stalls.is_empty() {
        CLIP_STALLS_ARMED.store(false, Ordering::Release);
    }
    taken
}

/// Create the internal pipeline for decode mode.
///
/// Pipeline: `uridecodebin` or `uridecodebin3` → (pad-added) → `clocksync` → `appsink`
/// The appsink callbacks push samples to the corresponding appsrc in the main pipeline.
pub fn create_decode_pipeline(
    instance_id: &str,
    state: &Arc<MediaPlayerState>,
    initial_uri: Option<&str>,
    decoder: Decoder,
    network_buffer: NetworkBuffer,
) -> Result<gst::Pipeline, BlockBuildError> {
    let pipeline_name = format!("mediaplayer-internal-{}", instance_id);
    let pipeline = gst::Pipeline::builder().name(&pipeline_name).build();

    let factory = decoder.factory();
    let source_id = format!("{}_{}", instance_id, factory);
    let source = gst::ElementFactory::make(factory)
        .name(&source_id)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", factory, e)))?;

    if decoder == Decoder::Decodebin3 {
        // decodebin3 decodes one stream of each type unless told otherwise.
        // Pick as many as the block has outputs for, in the order the
        // collection lists them, and nothing else - a stream nobody plays is
        // not worth decoding.
        let (videos, audios) = (state.video_appsrcs.len(), state.audio_appsrcs.len());
        source.connect("select-stream", false, move |args| {
            let collection = args[1].get::<gst::StreamCollection>().ok()?;
            let stream = args[2].get::<gst::Stream>().ok()?;
            Some(select_stream(&collection, &stream, videos, audios).to_value())
        });
    }
    network_buffer.apply(&source);

    if let Some(uri) = initial_uri {
        if state.stinger.enabled {
            apply_stinger_decoding(&source, uri);
            source.set_property("uri", super::stinger_source_uri(uri));
        } else {
            source.set_property("uri", uri);
        }
    }

    // Store weak ref to source element in state
    state.source_element.set(Some(&source));
    MediaPlayerState::hold_typefind_while_starting(&source, state);

    pipeline
        .add(&source)
        .map_err(|e| BlockBuildError::ElementCreation(format!("add uridecodebin: {}", e)))?;

    // Connect pad-added to dynamically create clocksync → appsink chains
    let pipeline_weak = pipeline.downgrade();
    let state_weak = Arc::downgrade(state);
    let instance_id_owned = instance_id.to_string();
    let sync = state.sync;

    source.connect_pad_added(move |_src, pad| {
        let pad_name = pad.name();
        debug!("Media Player: Internal pad added: {}", pad_name);

        let pipeline = match pipeline_weak.upgrade() {
            Some(p) => p,
            None => return,
        };
        let state = match state_weak.upgrade() {
            Some(s) => s,
            None => return,
        };

        // A stinger clip decoded in software reaches here still encoded;
        // the decoder goes in front of the bridge chain.
        let decoded = state
            .stinger
            .enabled
            .then(|| decode_in_software(&pipeline, pad, &instance_id_owned))
            .flatten();
        let pad = decoded.as_ref().unwrap_or(pad);
        let kind = TrackKind::of_pad(pad);
        route_pad(&pipeline, pad, &state, &instance_id_owned, sync, kind, "");
        state.mark_source_ready();
    });

    free_slot_on_pad_removed(&source, state, instance_id);

    // An `rtsp://` URI makes the source bin autoplug an RTP depayloader, so this
    // internal pipeline needs the same gstreamer#5057 workaround as the main one.
    rtp_hdrext::install(&pipeline);
    share_flow_contexts(&pipeline, state);

    Ok(pipeline)
}

/// Let the internal pipeline use the flow's GL context (#1099). A decoder that
/// outputs GL memory, VideoToolbox on macOS, otherwise hands the flow frames
/// from a GL context of its own, which no GL element in the flow can convert.
///
/// Only decode mode needs it: passthrough carries encoded media. The flow's
/// GL elements make their display when the flow goes to READY, and the
/// internal pipeline starts once the flow plays, so it asks for a display the
/// flow already has. A stinger clip may preroll earlier, but its appsink takes
/// system memory, so it makes no GL context of its own.
fn share_flow_contexts(pipeline: &gst::Pipeline, state: &MediaPlayerState) {
    if let Some(appsrc) = state.flow_anchor() {
        context_forward::install(pipeline, appsrc);
    }
}

/// Create the internal pipeline for passthrough mode.
///
/// Pipeline: `urisourcebin(parse-streams=true)` → (pad-added) → `clocksync` → `appsink`
pub fn create_passthrough_pipeline(
    instance_id: &str,
    state: &Arc<MediaPlayerState>,
    initial_uri: Option<&str>,
    network_buffer: NetworkBuffer,
) -> Result<gst::Pipeline, BlockBuildError> {
    let pipeline_name = format!("mediaplayer-internal-{}", instance_id);
    let pipeline = gst::Pipeline::builder().name(&pipeline_name).build();

    let source_id = format!("{}_urisourcebin", instance_id);
    let source = gst::ElementFactory::make("urisourcebin")
        .name(&source_id)
        .property("parse-streams", true)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("urisourcebin: {}", e)))?;
    network_buffer.apply(&source);

    if let Some(uri) = initial_uri {
        source.set_property("uri", uri);
    }

    // Store weak ref to source element in state
    state.source_element.set(Some(&source));
    MediaPlayerState::hold_typefind_while_starting(&source, state);

    pipeline
        .add(&source)
        .map_err(|e| BlockBuildError::ElementCreation(format!("add urisourcebin: {}", e)))?;

    // Connect pad-added for passthrough streams
    let pipeline_weak = pipeline.downgrade();
    let state_weak = Arc::downgrade(state);
    let instance_id_owned = instance_id.to_string();
    let sync = state.sync;

    source.connect_pad_added(move |_src, pad| {
        let pad_name = pad.name();
        debug!(
            "Media Player {}: urisourcebin pad added: {}",
            instance_id_owned, pad_name
        );

        if pad.direction() != gst::PadDirection::Src {
            return;
        }

        let pipeline = match pipeline_weak.upgrade() {
            Some(p) => p,
            None => return,
        };
        let state = match state_weak.upgrade() {
            Some(s) => s,
            None => return,
        };

        let caps = pad.current_caps().or_else(|| {
            let query_caps = pad.query_caps(None);
            if !query_caps.is_any() && !query_caps.is_empty() {
                Some(query_caps)
            } else {
                None
            }
        });
        debug!(
            "Media Player {}: Pad {} caps: {:?}",
            instance_id_owned,
            pad_name,
            caps.as_ref()
                .and_then(|c| c.structure(0))
                .map(|s| s.name().to_string())
        );

        match caps.as_ref().map(|c| TrackKind::from_caps(Some(c))) {
            Some(kind) => route_pad(
                &pipeline,
                pad,
                &state,
                &instance_id_owned,
                sync,
                kind,
                " (passthrough)",
            ),
            // No caps yet: a stream whose type is not known until data flows.
            // Offer it to a free video slot, then a free audio slot, the way
            // the block always has; with neither free, discard it.
            None => {
                for kind in [TrackKind::Video, TrackKind::Audio] {
                    if try_slot(&pipeline, pad, &state, &instance_id_owned, sync, kind) {
                        info!(
                            "Media Player {}: Linked untyped pad {} to {} (heuristic)",
                            instance_id_owned,
                            pad_name,
                            kind.name()
                        );
                        return;
                    }
                }
                discard_pad(&pipeline, pad, &instance_id_owned, "its type is not known");
            }
        }
        state.mark_source_ready();
    });

    free_slot_on_pad_removed(&source, state, instance_id);

    // An `rtsp://` URI makes the source bin autoplug an RTP depayloader, so this
    // internal pipeline needs the same gstreamer#5057 workaround as the main one.
    rtp_hdrext::install(&pipeline);

    Ok(pipeline)
}

/// Give a slot back when the pad holding it goes away, so the stream that
/// replaces it - an HLS variant switch swaps every stream pad - takes the same
/// output instead of being discarded as one too many. A discarded pad's
/// fakesink goes with it, or a live stream gathers one per variant switch.
fn free_slot_on_pad_removed(
    source: &gst::Element,
    state: &Arc<MediaPlayerState>,
    instance_id: &str,
) {
    let state_weak = Arc::downgrade(state);
    let instance_id = instance_id.to_string();
    source.connect_pad_removed(move |src, pad| {
        if let Some(state) = state_weak.upgrade() {
            debug!("Media Player: pad {} removed, freeing its slot", pad.name());
            state.free_slot_of(&pad.name());
        }
        let Some(bin) = src.parent().and_downcast::<gst::Bin>() else {
            return;
        };
        if let Some(sink) = bin.by_name(&discard_sink_name(&instance_id, &pad.name())) {
            let _ = sink.set_state(gst::State::Null);
            let _ = bin.remove(&sink);
        }
    });
}

fn discard_sink_name(instance_id: &str, pad_name: &str) -> String {
    format!("{}_discard_{}", instance_id, pad_name)
}

/// Which output a stream from the source element can go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackKind {
    Video,
    Audio,
    /// Subtitles, metadata and anything else this block has no output for.
    Other,
}

impl TrackKind {
    /// What a decoded pad carries: its stream's type where it has one
    /// (decodebin3 pads may have no caps yet), else its caps.
    fn of_pad(pad: &gst::Pad) -> Self {
        if let Some(stream) = pad.stream() {
            let t = stream.stream_type();
            if t.contains(gst::StreamType::VIDEO) {
                return TrackKind::Video;
            }
            if t.contains(gst::StreamType::AUDIO) {
                return TrackKind::Audio;
            }
        }
        let caps = pad.current_caps().or_else(|| Some(pad.query_caps(None)));
        TrackKind::from_caps(caps.as_ref())
    }

    fn from_caps(caps: Option<&gst::Caps>) -> Self {
        match caps.and_then(|c| c.structure(0)).map(|s| s.name()) {
            Some(n) if n.starts_with("video/") => TrackKind::Video,
            Some(n) if n.starts_with("audio/") => TrackKind::Audio,
            _ => TrackKind::Other,
        }
    }

    fn name(self) -> &'static str {
        match self {
            TrackKind::Video => "video",
            TrackKind::Audio => "audio",
            TrackKind::Other => "other",
        }
    }
}

/// decodebin3's `select-stream` answer: 1 for the first `videos` video and
/// `audios` audio streams of `collection`, 0 for every other stream. Streams
/// the source flags as its default (`SELECT`, from an HLS `DEFAULT=YES`
/// rendition, say) come first, then the rest in collection order, so one
/// audio output plays the source's default language wherever it is listed.
fn select_stream(
    collection: &gst::StreamCollection,
    stream: &gst::Stream,
    videos: usize,
    audios: usize,
) -> i32 {
    let kind_of = |s: &gst::Stream| {
        let t = s.stream_type();
        if t.contains(gst::StreamType::VIDEO) {
            TrackKind::Video
        } else if t.contains(gst::StreamType::AUDIO) {
            TrackKind::Audio
        } else {
            TrackKind::Other
        }
    };
    let kind = kind_of(stream);
    let room = match kind {
        TrackKind::Video => videos,
        TrackKind::Audio => audios,
        TrackKind::Other => 0,
    };
    let is_default = |s: &gst::Stream| s.stream_flags().contains(gst::StreamFlags::SELECT);
    let mut ranked: Vec<gst::Stream> = collection.iter().filter(|s| kind_of(s) == kind).collect();
    // Stable: defaults first, each group keeps collection order.
    ranked.sort_by_key(|s| !is_default(s));
    let rank = ranked
        .iter()
        .position(|s| s.stream_id() == stream.stream_id())
        .unwrap_or(usize::MAX);
    i32::from(rank < room)
}

/// Send a new stream to the next free output of its kind, or discard it.
///
/// A file can carry more tracks than the block has outputs for - a second
/// audio language, subtitles - and a stream pad left unlinked stops the whole
/// source with `not-linked`, so every pad is either bridged or discarded.
/// Make `source` (a `uridecodebin3` or `uridecodebin`) stop at the encoded
/// video of `uri` when the stinger analysis found that the hardware decoder
/// it would pick cannot decode it, and decode everything as usual otherwise.
/// [`decode_in_software`] then decodes the encoded stream.
pub(super) fn apply_stinger_decoding(source: &gst::Element, uri: &str) {
    let Some(default) = source.factory().and_then(|f| default_caps(&f)) else {
        return;
    };
    let caps = match crate::stinger::analysis::software_only(uri) {
        Some(encoded) => crate::gst::software_decoder::stop_at(&default, &encoded),
        None => default,
    };
    source.set_property("caps", &caps);
    // `uridecodebin3` hands its caps to the `decodebin3` inside it when it
    // builds it, not on a later change, so a clip loaded again has to set
    // them there too.
    if let Some(bin) = source.downcast_ref::<gst::Bin>() {
        for child in bin.iterate_elements().into_iter().flatten() {
            if child.factory().is_some_and(|f| f.name() == "decodebin3") {
                child.set_property("caps", &caps);
            }
        }
    }
}

/// The `caps` a fresh element of `factory` starts with. The property's
/// declared default is empty; the element sets its own in its constructor.
fn default_caps(factory: &gst::ElementFactory) -> Option<gst::Caps> {
    static DEFAULTS: LazyLock<Mutex<HashMap<String, Option<gst::Caps>>>> =
        LazyLock::new(Default::default);
    let mut defaults = DEFAULTS.lock().unwrap_or_else(|p| p.into_inner());
    defaults
        .entry(factory.name().to_string())
        .or_insert_with(|| {
            factory
                .create()
                .build()
                .ok()
                .and_then(|e| e.property::<Option<gst::Caps>>("caps"))
        })
        .clone()
}

/// Decode encoded video on `pad` with the best software decoder for it, and
/// return the decoder's source pad. `None` for a pad that is not encoded
/// video, which is every pad unless [`apply_stinger_decoding`] stopped the
/// source at one.
fn decode_in_software(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    instance_id: &str,
) -> Option<gst::Pad> {
    // The stream's caps are its encoded format, also on a pad the source
    // decodes; the pad carries that format only when the source was told to
    // stop at it. Its caps are not set yet when the pad is added.
    let caps = pad.stream().and_then(|s| s.caps())?;
    if !crate::gst::software_decoder::is_encoded_picture(&caps) {
        return None;
    }
    let name = caps.structure(0)?.name().to_string();
    if !pad
        .query_caps(None)
        .iter()
        .any(|s| s.name() == name.as_str())
    {
        return None;
    }
    let Some(factory) = crate::gst::software_decoder::best_for(&caps) else {
        warn!(
            "Media Player {}: no software decoder for {}",
            instance_id, name
        );
        return None;
    };
    let decoder = match factory.create().build() {
        Ok(d) => d,
        Err(e) => {
            warn!("Media Player {}: {}: {}", instance_id, factory.name(), e);
            return None;
        }
    };
    if pipeline.add(&decoder).is_err() || decoder.sync_state_with_parent().is_err() {
        let _ = pipeline.remove(&decoder);
        return None;
    }
    let sink = decoder.static_pad("sink")?;
    if let Err(e) = pad.link(&sink) {
        warn!(
            "Media Player {}: link {} to {}: {:?}",
            instance_id,
            name,
            factory.name(),
            e
        );
        let _ = decoder.set_state(gst::State::Null);
        let _ = pipeline.remove(&decoder);
        return None;
    }
    info!(
        "Media Player {}: decoding {} in software with {}",
        instance_id,
        name,
        factory.name()
    );
    decoder.static_pad("src")
}

fn route_pad(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    state: &Arc<MediaPlayerState>,
    instance_id: &str,
    sync: bool,
    kind: TrackKind,
    mode: &str,
) {
    if kind == TrackKind::Other {
        discard_pad(pipeline, pad, instance_id, "it is not audio or video");
        return;
    }
    if !try_slot(pipeline, pad, state, instance_id, sync, kind) {
        let reason = format!(
            "every {} output is taken; raise num_{}_tracks to keep it",
            kind.name(),
            kind.name()
        );
        discard_pad(pipeline, pad, instance_id, &reason);
        return;
    }
    debug!(
        "Media Player {}: Linked internal {} chain{}",
        instance_id,
        kind.name(),
        mode
    );
}

/// Claim the next free slot of `kind` and bridge `pad` to it. Returns false,
/// with the slot given back, when there is no free slot or the link fails.
fn try_slot(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    state: &Arc<MediaPlayerState>,
    instance_id: &str,
    sync: bool,
    kind: TrackKind,
) -> bool {
    let (slots, appsrcs) = match kind {
        TrackKind::Video => (&state.video_slots, &state.video_appsrcs),
        TrackKind::Audio => (&state.audio_slots, &state.audio_appsrcs),
        TrackKind::Other => return false,
    };
    // pad-added can fire from several streaming threads at once, so the slot
    // is claimed under the lock. Not a per-buffer path.
    let slot = {
        let mut slots = slots.lock().unwrap_or_else(|p| p.into_inner());
        let Some(free) = slots.iter().position(Option::is_none) else {
            return false;
        };
        slots[free] = Some(pad.name().to_string());
        free
    };
    let Some(appsrc) = appsrcs.get(slot) else {
        state.free_slot_of(&pad.name());
        return false;
    };
    let sfx = super::builder::slot_suffix(slot);
    match link_pad_through_clocksync(
        pipeline,
        pad,
        appsrc,
        state,
        &format!("{}_clocksync_{}{}", instance_id, kind.name(), sfx),
        &format!("{}_appsink_{}{}", instance_id, kind.name(), sfx),
        sync,
        kind.name(),
    ) {
        Ok(()) => {
            info!(
                "Media Player {}: {} track {} -> {}_out{}",
                instance_id,
                kind.name(),
                slot,
                kind.name(),
                sfx
            );
            true
        }
        Err(e) => {
            error!(
                "Media Player {}: Failed to link {} chain: {}",
                instance_id,
                kind.name(),
                e
            );
            state.free_slot_of(&pad.name());
            false
        }
    }
}

/// Link a stream nobody will use to a fakesink, so it does not stop the source.
fn discard_pad(pipeline: &gst::Pipeline, pad: &gst::Pad, instance_id: &str, reason: &str) {
    let sink = match gst::ElementFactory::make("fakesink")
        .name(discard_sink_name(instance_id, &pad.name()))
        .property("sync", false)
        .property("async", false)
        .build()
    {
        Ok(sink) => sink,
        Err(e) => {
            error!("Media Player {}: fakesink: {}", instance_id, e);
            return;
        }
    };
    if pipeline.add(&sink).is_err() {
        return;
    }
    let _ = sink.sync_state_with_parent();
    match sink.static_pad("sink").map(|sp| pad.link(&sp)) {
        Some(Ok(_)) => info!(
            "Media Player {}: Discarding track {}: {}",
            instance_id,
            pad.name(),
            reason
        ),
        _ => warn!(
            "Media Player {}: Could not discard track {}",
            instance_id,
            pad.name()
        ),
    }
}

/// Link `[queue →] clocksync → appsink` and start the elements, before the
/// upstream pad is linked: urisourcebin's internal multiqueue pushes buffered
/// data the instant that link is made, and the elements must be ready for it.
fn assemble_chain(
    queue: Option<&gst::Element>,
    clocksync: &gst::Element,
    appsink: &gst::Element,
) -> Result<(), String> {
    clocksync
        .link(appsink)
        .map_err(|e| format!("link clocksync to appsink: {:?}", e))?;
    if let Some(queue) = queue {
        queue
            .link(clocksync)
            .map_err(|e| format!("link queue to clocksync: {:?}", e))?;
    }

    // clocksync must reach PLAYING explicitly: its internal flushing
    // flag is only cleared during PAUSED→PLAYING. sync_state_with_parent
    // would leave it in PAUSED (matching the pipeline during preroll),
    // which silently drops all buffers via FLUSHING.
    clocksync
        .set_state(gst::State::Playing)
        .map_err(|e| format!("set clocksync to Playing: {:?}", e))?;
    appsink
        .sync_state_with_parent()
        .map_err(|e| format!("sync appsink state: {:?}", e))?;
    if let Some(queue) = queue {
        queue
            .sync_state_with_parent()
            .map_err(|e| format!("sync queue state: {:?}", e))?;
    }
    Ok(())
}

/// Link a dynamic pad through clocksync → appsink, with appsink bridging to the given appsrc.
///
/// The bridge computes a timestamp offset from the first buffer:
///   `offset = main_running_time - buffer_pts`
/// and applies it to all subsequent buffers so PTS aligns with the main pipeline clock.
/// The offset is shared (via `ts_offset`) between audio and video streams for A/V sync.
#[allow(clippy::too_many_arguments)]
fn link_pad_through_clocksync(
    pipeline: &gst::Pipeline,
    src_pad: &gst::Pad,
    appsrc: &gst_app::AppSrc,
    state: &Arc<MediaPlayerState>,
    clocksync_name: &str,
    appsink_name: &str,
    sync: bool,
    media_type: &str,
) -> Result<(), String> {
    // In passthrough a queue goes in front of the clocksync, so each output
    // gets a streaming thread of its own. Without one, a source that carries
    // audio and video in one stream (an HLS variant in MPEG-TS) feeds every
    // output from the demuxer's single thread. The first video buffer then
    // blocks that thread in the appsink's preroll, the audio appsink never
    // gets a buffer, and the internal pipeline never reaches PLAYING (issue
    // #1062). Decode mode has decodebin's multiqueue there already.
    let queue_name = (!state.decode).then(|| format!("{}_queue", clocksync_name));
    let entry_name = queue_name.as_deref().unwrap_or(clocksync_name);

    // The slot's chain is already there when an earlier pad held it - an HLS
    // variant switch replaces the stream pads mid-playback. The new pad takes
    // over the same chain, so the output carries on.
    if let Some(existing) = pipeline.by_name(entry_name) {
        let sink = existing
            .static_pad("sink")
            .ok_or_else(|| format!("{} has no sink pad", entry_name))?;
        if sink.is_linked() {
            return Err(format!("{} is still fed by another pad", entry_name));
        }
        return src_pad
            .link(&sink)
            .map(|_| ())
            .map_err(|e| format!("relink pad to {}: {:?}", entry_name, e));
    }

    let queue = queue_name
        .as_deref()
        .map(|name| {
            gst::ElementFactory::make("queue")
                .name(name)
                .build()
                .map_err(|e| format!("queue: {}", e))
        })
        .transpose()?;

    let clocksync = gst::ElementFactory::make("clocksync")
        .name(clocksync_name)
        .property("sync", sync)
        .build()
        .map_err(|e| format!("clocksync: {}", e))?;

    let appsink = gst_app::AppSink::builder()
        .name(appsink_name)
        .sync(false)
        .build();
    // A stinger clip's frames in system memory. A hardware decoder left to
    // choose keeps them in GL memory, and VideoToolbox does that in NV12,
    // dropping ProRes 4444's alpha; asked for system memory it gives AYUV64,
    // alpha and all. The mixer's stinger input adapts the pixel format.
    if state.stinger.enabled && media_type == "video" {
        appsink.set_caps(Some(
            &gst::Caps::builder("video/x-raw")
                .features([gst::CAPS_FEATURE_MEMORY_SYSTEM_MEMORY])
                .build(),
        ));
    }

    let appsink_element = appsink.upcast_ref::<gst::Element>();

    let chain: Vec<&gst::Element> = queue.iter().chain([&clocksync, appsink_element]).collect();
    pipeline
        .add_many(chain.iter().copied())
        .map_err(|e| format!("add elements: {}", e))?;

    // A chain that fails half-built is taken out again. Left in, it would
    // hold the slot's names: the next pad would find no entry to relink to,
    // fail to add a new chain under the same names, and the output would
    // stay dead until the next file.
    let assembled = assemble_chain(queue.as_ref(), &clocksync, appsink_element);
    if let Err(e) = assembled {
        for element in &chain {
            let _ = element.set_state(gst::State::Null);
        }
        let _ = pipeline.remove_many(chain.iter().copied());
        return Err(e);
    }

    if sync {
        timing::arm(&clocksync, &state.timing, &state.main_pipeline);
    }

    // A stinger clip source tells a cue when the clip's first frame is parked
    // here, and a take where that frame is in the clip. The first buffer into
    // a new chain is the loaded clip's first frame, so a new chain always
    // gets the one-shot park probe: a cue that loaded the clip found no chain
    // to arm, and one that comes later rewinds and arms its own. Never on a
    // relinked chain above: that is an HLS stream carrying on, not a clip.
    if state.stinger.enabled
        && clocksync_name == super::state::StingerPlayback::park_clocksync_name(&state.block_id)
    {
        if take_test_stall(state.flow_id, &state.block_id) {
            src_pad.add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop);
        }
        if let Some(sink) = clocksync.static_pad("sink") {
            state.stinger.arm_park_probe(&sink);
        }
    }

    // Set up bridge callback: appsink -> appsrc, restamped into the main
    // pipeline's running time.
    let appsrc_weak = appsrc.downgrade();
    let media_type_owned = media_type.to_string();
    let timing = Arc::clone(&state.timing);
    let is_paused = Arc::clone(&state.is_paused);
    // Sync off: nothing paces the player, so the consumer does.
    let backpressure = (!sync).then(|| Arc::clone(&state.backpressure));
    let main_pipeline_weak = state.main_pipeline.clone();
    let internal_pipeline_weak = pipeline.downgrade();
    let instance = clocksync_name
        .split("_clocksync_")
        .next()
        .unwrap_or_default()
        .to_string();
    // Only a stinger source's bridge looks for test holds; an ordinary
    // player's never touches the flag.
    let test_holds = state.stinger.enabled;
    let mut pushed: u64 = 0;
    let mut dropped_unstamped: u64 = 0;
    // The main pipeline's clock and base time, read once instead of per buffer.
    let mut main_clock: Option<(gst::Clock, gst::ClockTime)> = None;

    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                // A paused player sends nothing, whatever state its elements
                // report: a stream that starts late has reached this callback
                // after a pause (#1469). Before the timing below, so a dropped
                // buffer sets no baseline.
                if is_paused.load(Ordering::SeqCst) {
                    return Ok(gst::FlowSuccess::Ok);
                }
                let appsrc = match appsrc_weak.upgrade() {
                    Some(a) => a,
                    None => {
                        debug!(
                            "Media Player bridge: {} appsrc gone, stopping",
                            media_type_owned
                        );
                        return Err(gst::FlowError::Eos);
                    }
                };
                // Before the timing below, and a buffer whose wait a seek
                // ended is dropped, so that it sets no baseline from before it.
                if let Some(backpressure) = &backpressure {
                    let pad = sink.static_pad("sink").ok_or(gst::FlowError::Error)?;
                    if !backpressure.wait_for_room(&appsrc, &pad, &is_paused)
                        || is_paused.load(Ordering::SeqCst)
                    {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                }

                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let pts = buffer.pts();
                // Placed by its PTS, or by its DTS when it has none: in
                // passthrough a demuxer or parser may leave an encoded frame
                // with a DTS only (an MPEG-TS PES between PTS stamps, a parser
                // that cannot order B-frames), and dropping it breaks the
                // stream for every consumer. A buffer with neither stops here.
                // Nothing downstream can place it: a recorder's `qtmux` answers
                // it with `Buffer has no PTS` and GST_FLOW_ERROR, which takes
                // the whole flow down.
                let Some(stamp) = pts.or(buffer.dts()) else {
                    dropped_unstamped += 1;
                    if dropped_unstamped == 1 || dropped_unstamped.is_multiple_of(100) {
                        warn!(
                            "Media Player bridge: dropped {} buffer(s) with no timestamp on the {} stream",
                            dropped_unstamped, media_type_owned
                        );
                    }
                    return Ok(gst::FlowSuccess::Ok);
                };
                let rt = sample
                    .segment()
                    .and_then(|s| s.downcast_ref::<gst::ClockTime>())
                    .and_then(|s| s.to_running_time(stamp))
                    .unwrap_or(stamp);

                if main_clock.is_none() {
                    main_clock = main_pipeline_weak
                        .upgrade()
                        .and_then(|p| Some((p.clock()?, p.base_time()?)));
                }
                // The main pipeline is not playing yet: the push would fail
                // anyway, so take no baseline from it.
                let Some((clock, base)) = main_clock.as_ref() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                if test_holds && BRIDGE_HOLDS_ARMED.load(Ordering::Relaxed) {
                    wait_out_test_hold(&instance, &media_type_owned);
                }
                let now = clock.time().saturating_sub(*base).nseconds() as i64;
                let placed = timing.place(rt.nseconds() as i64, now, sync);
                if let Some(lateness) = placed.resynced_after {
                    timing::log_resync(&instance, &media_type_owned, lateness, &timing);
                    if let (Some(internal), Some(offset)) =
                        (internal_pipeline_weak.upgrade(), timing.clocksync_offset())
                    {
                        timing::apply_sync_offset(&internal, offset);
                    }
                }

                // Move PTS and DTS by the same step, so their spacing holds. A
                // buffer that came without a PTS leaves without one.
                let step = placed.running_time.max(0) - stamp.nseconds() as i64;
                let mut new_buf = buffer.copy();
                {
                    let buf_ref = new_buf.make_mut();
                    if pts.is_some() {
                        buf_ref.set_pts(gst::ClockTime::from_nseconds(
                            placed.running_time.max(0) as u64,
                        ));
                    }
                    if let Some(dts) = buffer.dts() {
                        let adj = (dts.nseconds() as i64 + step).max(0) as u64;
                        buf_ref.set_dts(gst::ClockTime::from_nseconds(adj));
                    }
                }
                let caps = sample.caps_owned();
                let mut builder = gst::Sample::builder().buffer(&new_buf);
                if let Some(caps) = caps.as_ref() {
                    builder = builder.caps(caps);
                }
                let push_result = appsrc.push_sample(&builder.build());
                #[cfg(test)]
                timing.pushes.record(timing::Push {
                    video: media_type_owned == "video",
                    pts: placed.running_time.max(0),
                    at: now,
                    resynced_after: placed.resynced_after,
                    accepted: push_result.is_ok(),
                });

                // Don't kill the appsink on transient errors (e.g. FLUSHING while
                // the main pipeline is still starting). Drop the sample and retry
                // on the next one — the appsrc will accept data once it's ready.
                match push_result {
                    Ok(_) => {
                        if pushed == 0 {
                            info!(
                                "Media Player bridge: {} first sample delivered, pts={:?}",
                                media_type_owned, pts
                            );
                        }
                        pushed += 1;
                        Ok(gst::FlowSuccess::Ok)
                    }
                    Err(e) => {
                        if pushed == 0 {
                            debug!(
                                "Media Player bridge: {} push_sample failed ({:?}), waiting for appsrc",
                                media_type_owned, e
                            );
                        }
                        Ok(gst::FlowSuccess::Ok)
                    }
                }
            })
            .build(),
    );

    // Link upstream LAST: this triggers data flow from urisourcebin's
    // multiqueue. All downstream elements are now started and the
    // callback is installed, so the first buffer will be handled correctly.
    let entry = queue.as_ref().unwrap_or(&clocksync);
    let entry_sink = entry
        .static_pad("sink")
        .ok_or_else(|| format!("{} has no sink pad", entry_name))?;
    src_pad
        .link(&entry_sink)
        .map_err(|e| format!("link pad to {}: {:?}", entry_name, e))?;

    debug!(
        "Media Player: Created {} bridge chain: {}clocksync(sync={}) -> appsink -> appsrc",
        media_type,
        if queue.is_some() { "queue -> " } else { "" },
        sync
    );

    Ok(())
}

/// What the operator is told when the internal pipeline fails on `file`.
/// An `https://` stream on a host whose GIO has no TLS backend fails with only
/// `Internal data stream error` from `souphttpsrc`, so the missing backend is
/// named. The reason in the error's `debug` string follows the error (#1766).
/// The text reaches API clients, so the file, which may be a URI with a
/// secret, is masked as the error and its reason are.
fn internal_error_text(
    file: Option<&str>,
    error: &str,
    debug: Option<&str>,
    tls_available: bool,
) -> String {
    let cause = with_reason(error.trim_end_matches('.'), debug);
    let cause = cause.trim_end_matches('.');
    let mut text = match file {
        Some(name) => format!(
            "Media Player could not play {}: {}",
            redact::text(name),
            cause
        ),
        None => format!("Media Player: {}", cause),
    };
    if !tls_available && file.is_some_and(crate::gst::tls::needs_tls) {
        text.push_str(". ");
        text.push_str(crate::gst::tls::NO_TLS_HINT);
    }
    text
}

/// Advance the playlist when the internal pipeline reaches EOS.
///
/// The EOS is seen as it is posted, on the streaming thread that posts it,
/// so it can be tied to the file switch it belongs to: one queued for the
/// signal watch is only dispatched later, perhaps after a switch, and would
/// then advance past the file just switched to. An EOS posted during a
/// switch is the old file's and is dropped here; one posted before a switch
/// that has happened since is dropped by `advance_after_eos`.
///
/// The advance itself waits for the control lock and changes the pipeline's
/// state, neither of which a streaming thread may do, so it runs on a thread
/// of its own. The handler holds the state weakly: the bus belongs to a
/// pipeline the state owns.
fn watch_for_eos(
    bus: &gst::Bus,
    state: &Arc<MediaPlayerState>,
    flow_id: FlowId,
    block_id: String,
    events: EventBroadcaster,
) {
    bus.enable_sync_message_emission();
    // A source that fails sets nothing more up: let control calls go on.
    let failed = Arc::downgrade(state);
    bus.connect_sync_message(Some("error"), move |_bus, _msg| {
        if let Some(player) = failed.upgrade() {
            player.mark_source_ready();
        }
    });
    let state = Arc::downgrade(state);
    bus.connect_sync_message(Some("eos"), move |_bus, _msg| {
        let Some(player) = state.upgrade() else {
            return;
        };
        player.mark_source_ready();
        let Some(generation) = player.eos_generation() else {
            debug!("Media Player {}: Ignoring EOS during file switch", block_id);
            return;
        };
        info!("Media Player {}: Internal pipeline EOS", block_id);
        let block_id = block_id.clone();
        let events = events.clone();
        let spawned = std::thread::Builder::new()
            .name("media-player-eos".to_string())
            .spawn(move || match player.advance_after_eos(generation) {
                Ok(true) => info!("Media Player {}: Advanced to next file", block_id),
                Ok(false) => debug!(
                    "Media Player {}: Ignoring EOS of a file switched away from",
                    block_id
                ),
                Err(e) => {
                    info!("Media Player {}: End of playlist: {}", block_id, e);
                    events.broadcast(StromEvent::MediaPlayerStateChanged {
                        flow_id,
                        block_id,
                        state: strom_types::mediaplayer::PlayerState::Stopped,
                        current_file: None,
                    });
                }
            });
        if let Err(e) = spawned {
            error!("Media Player: Failed to spawn EOS thread: {}", e);
        }
    });
}

/// Watch the internal pipeline's bus for EOS, errors, and state changes.
///
/// EOS triggers advancing to the next file instead of propagating downstream.
/// State changes are broadcast as `MediaPlayerStateChanged` events.
pub fn watch_internal_bus(
    pipeline: &gst::Pipeline,
    state: Arc<MediaPlayerState>,
    flow_id: FlowId,
    block_id: String,
    events: EventBroadcaster,
) {
    let bus = match pipeline.bus() {
        Some(b) => b,
        None => {
            warn!("Media Player {}: Internal pipeline has no bus", block_id);
            return;
        }
    };

    bus.add_signal_watch();

    let state_for_bus = Arc::clone(&state);
    let block_id_for_watch = block_id.clone();
    let (block_id_for_eos, events_for_eos) = (block_id.clone(), events.clone());

    let handler = bus.connect_message(None, move |_bus, msg| {
        use gst::MessageView;

        match msg.view() {
            MessageView::StateChanged(state_msg) => {
                let is_pipeline = msg
                    .src()
                    .map(|s| s.type_() == gst::Pipeline::static_type())
                    .unwrap_or(false);
                if is_pipeline {
                    let new_state = state_msg.current();
                    let player_state = match new_state {
                        gst::State::Playing => strom_types::mediaplayer::PlayerState::Playing,
                        gst::State::Paused => strom_types::mediaplayer::PlayerState::Paused,
                        _ => strom_types::mediaplayer::PlayerState::Stopped,
                    };

                    events.broadcast(StromEvent::MediaPlayerStateChanged {
                        flow_id,
                        block_id: block_id.clone(),
                        state: player_state,
                        current_file: state_for_bus.current_file(),
                    });
                }
            }
            MessageView::Error(err) => {
                error!(
                    "Media Player {}: Internal pipeline error: {} ({:?})",
                    block_id,
                    err.error(),
                    err.debug()
                );
                // The internal pipeline's bus is not the flow's, so its errors
                // reach no one unless they are sent on here. Left in the log
                // only, a file or stream that cannot play shows as playing,
                // with nothing on the outputs and no reason (issue #1079).
                events.broadcast(StromEvent::PipelineError {
                    flow_id,
                    error: internal_error_text(
                        state_for_bus.current_file().as_deref(),
                        &err.error().to_string(),
                        err.debug().as_deref(),
                        crate::gst::tls::tls_available(),
                    ),
                    source: Some(block_id.clone()),
                });
            }
            _ => {}
        }
    });

    // The closure just took an `Arc` on the state that owns this pipeline, so
    // the state can only ever be dropped if someone disconnects the handler.
    // `shutdown()` is that someone, and this id is how it finds it. A second
    // watch on the same bus would strand the first, so retire it here.
    let previous = match state.bus_watch.lock() {
        Ok(mut guard) => guard.replace(handler),
        Err(poisoned) => poisoned.into_inner().replace(handler),
    };
    if let Some(previous) = previous {
        warn!(
            "Media Player {}: Replacing an existing internal bus watch",
            block_id_for_watch
        );
        bus.disconnect(previous);
        bus.remove_signal_watch();
    } else {
        // The EOS and error handlers hold the state weakly and stay for the
        // bus's life, so the first watch installs them for good.
        watch_for_eos(&bus, &state, flow_id, block_id_for_eos, events_for_eos);
    }
}

#[cfg(test)]
mod tests {
    use super::super::state::Playlist;
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Mutex, RwLock};

    /// The bare minimum for the two pipeline constructors: they read `sync` and
    /// stash a weak ref to the source element, nothing else, before returning.
    fn test_state() -> Arc<MediaPlayerState> {
        Arc::new(MediaPlayerState {
            backpressure: Default::default(),
            instance_id: uuid::Uuid::new_v4(),
            source_element: gst::glib::WeakRef::new(),
            internal_pipeline: RwLock::new(None),
            video_appsrcs: Vec::new(),
            audio_appsrcs: Vec::new(),
            playlist: RwLock::new(Playlist {
                files: Vec::new(),
                current_index: 0,
            }),
            is_paused: Arc::new(AtomicBool::new(false)),
            ended: AtomicBool::new(false),
            loop_playlist: AtomicBool::new(false),
            eos_at_end: false,
            block_id: "test".to_string(),
            flow_id: uuid::Uuid::new_v4(),
            control: Mutex::new(()),
            switch_generation: std::sync::atomic::AtomicU64::new(0),
            source_ready: std::sync::Mutex::new(true),
            source_ready_cv: std::sync::Condvar::new(),
            starting: std::sync::Mutex::new(None),
            starting_cv: std::sync::Condvar::new(),
            video_slots: MediaPlayerState::free_slots(0),
            audio_slots: MediaPlayerState::free_slots(0),
            decode: true,
            sync: true,
            media_path: std::env::temp_dir(),
            timing: Arc::new(super::super::timing::Timing::new(0)),
            main_pipeline: gst::glib::WeakRef::new(),
            bus_watch: Mutex::new(None),
            stinger: Default::default(),
        })
    }

    /// An `rtsp://` URI makes `uridecodebin`/`urisourcebin` autoplug an RTP
    /// depayloader inside this pipeline, at which point it needs the
    /// gstreamer#5057 workaround exactly as much as the main pipeline does —
    /// the abort takes down the whole process, not just this flow.
    ///
    /// CI cannot serve an RTSP stream, so the test stands in for the autoplugged
    /// element by adding a depayloader to a nested bin after construction. That
    /// is the same path `deep-element-added` sees, and it fails if the
    /// `rtp_hdrext::install()` call is removed from the constructor.
    fn assert_hdrext_disabled_on_late_depayloader(pipeline: &gst::Pipeline) {
        let inner = gst::Bin::builder().name("inner").build();
        pipeline.add(&inner).unwrap();

        let depay = gst::ElementFactory::make("rtph264depay")
            .build()
            .expect("rtph264depay is in gstreamer1.0-plugins-good, installed in CI")
            .downcast::<gstreamer_rtp::RTPBaseDepayload>()
            .expect("rtph264depay derives from GstRTPBaseDepayload");
        inner.add(&depay).unwrap();

        assert_eq!(
            rtp_hdrext::is_enabled(&depay),
            Some(false),
            "a depayloader autoplugged in the Media Player's internal pipeline still \
             has RTP header extension aggregation enabled — an interrupted H264 \
             fragmentation unit from an rtsp:// source will abort the whole process \
             (gstreamer#5057)"
        );
    }

    /// Parse a test-file writer whose `filesink` is named `out`, and point it
    /// at `path`. The path goes in as a property, not in the launch string:
    /// there a Windows path's backslashes are read as escapes, so the file was
    /// written somewhere else and the URI pointed at nothing.
    fn file_writer(description: &str, path: &std::path::Path) -> gst::Element {
        let writer = gst::parse::launch(description)
            .expect("matroskamux, videotestsrc and audiotestsrc are installed in CI");
        writer
            .downcast_ref::<gst::Bin>()
            .and_then(|bin| bin.by_name("out"))
            .expect("the writer has a filesink named out")
            .set_property("location", path);
        writer
    }

    /// A Matroska file with one video track and two audio tracks, all raw so no
    /// decoder is needed, each about a second long: decodebin3 can let a 0.2 s
    /// track end before it ever exposes a pad for it. matroska and the test sources are in
    /// gstreamer1.0-plugins-good/-base, installed in CI.
    fn write_two_audio_track_file(dir: &std::path::Path) -> String {
        let path = dir.join("two-audio.mkv");
        let pipeline = file_writer(
            "matroskamux name=mux ! filesink name=out \
             videotestsrc num-buffers=15 ! video/x-raw,format=I420,width=64,height=48,framerate=15/1 ! mux. \
             audiotestsrc num-buffers=47 ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! mux. \
             audiotestsrc num-buffers=47 wave=silence ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! mux.",
            &path,
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        let msg = bus
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(20),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("writing the test file finishes");
        assert!(matches!(msg.view(), gst::MessageView::Eos(_)), "{:?}", msg);
        pipeline.set_state(gst::State::Null).unwrap();
        super::super::file_uri(&path)
    }

    /// A state with `video` and `audio` slots, backed by appsrcs that are in no
    /// pipeline: pushes to them fail, which the bridge treats as "not ready
    /// yet", so the internal pipeline runs to its end on its own.
    fn state_with_slots(video: usize, audio: usize) -> Arc<MediaPlayerState> {
        let appsrcs = |n: usize| (0..n).map(|_| gst_app::AppSrc::builder().build()).collect();
        let mut state = Arc::try_unwrap(test_state()).ok().unwrap();
        state.video_appsrcs = appsrcs(video);
        state.audio_appsrcs = appsrcs(audio);
        state.video_slots = MediaPlayerState::free_slots(video);
        state.audio_slots = MediaPlayerState::free_slots(audio);
        state.sync = false;
        Arc::new(state)
    }

    /// Play `uri` through a Media Player internal pipeline and return the
    /// message it ends with: EOS when every track found a home, an error when
    /// one was left unlinked.
    fn play_to_end(pipeline: &gst::Pipeline) -> gst::Message {
        pipeline.set_state(gst::State::Playing).unwrap();
        let msg = pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(20),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("the internal pipeline reaches EOS or an error");
        pipeline.set_state(gst::State::Null).unwrap();
        msg
    }

    /// The element a routed pad ended up linked to.
    fn peer_factory(pad: &gst::Pad) -> Option<String> {
        pad.peer()
            .and_then(|peer| peer.parent_element())
            .and_then(|el| el.factory())
            .map(|f| f.name().to_string())
    }

    /// A stream with nowhere to go - a second audio rendition, subtitles - used
    /// to be left unlinked. On SVT's live HLS that stopped the whole source
    /// with `not-linked` within a few frames. Every pad has to end up linked:
    /// to the bridge when there is a free output, to a fakesink otherwise.
    #[test]
    fn a_track_with_no_free_output_is_linked_to_a_fakesink() {
        let _ = gst::init();
        for (kind, caps) in [
            (TrackKind::Audio, "audio/x-raw"),
            (TrackKind::Video, "video/x-raw"),
            (TrackKind::Other, "text/x-raw"),
        ] {
            let pipeline = gst::Pipeline::new();
            let src = gst::ElementFactory::make("identity").build().unwrap();
            pipeline.add(&src).unwrap();
            let pad = src.static_pad("src").unwrap();
            // No output slots at all: every track is one too many.
            let state = state_with_slots(0, 0);

            route_pad(&pipeline, &pad, &state, "test", false, kind, "");

            assert!(pad.is_linked(), "a {} track was left unlinked", caps);
            assert_eq!(peer_factory(&pad).as_deref(), Some("fakesink"), "{}", caps);
        }
    }

    #[test]
    fn a_track_with_a_free_output_is_bridged_and_the_next_one_discarded() {
        let _ = gst::init();
        let pipeline = gst::Pipeline::new();
        let state = state_with_slots(0, 1);
        let mut pads = Vec::new();
        for _ in 0..2 {
            let src = gst::ElementFactory::make("identity").build().unwrap();
            pipeline.add(&src).unwrap();
            let pad = src.static_pad("src").unwrap();
            route_pad(&pipeline, &pad, &state, "test", false, TrackKind::Audio, "");
            pads.push(pad);
        }
        assert_eq!(peer_factory(&pads[0]).as_deref(), Some("clocksync"));
        assert_eq!(peer_factory(&pads[1]).as_deref(), Some("fakesink"));
        let _ = pipeline.set_state(gst::State::Null);
    }

    /// A source pad on a bin, the way uridecodebin exposes its streams.
    fn ghost_src(bin: &gst::Bin, name: &str) -> gst::Pad {
        let inner = gst::ElementFactory::make("identity").build().unwrap();
        bin.add(&inner).unwrap();
        let pad = gst::GhostPad::builder_with_target(&inner.static_pad("src").unwrap())
            .unwrap()
            .name(name)
            .build();
        pad.set_active(true).unwrap();
        bin.add_pad(&pad).unwrap();
        pad.upcast()
    }

    /// An HLS variant switch removes every stream pad and exposes new ones. The
    /// slots used to stay taken, so after the first quality switch the new
    /// video and audio were discarded as one too many and the outputs went
    /// silent. The pad that replaces one has to take over the same output.
    ///
    /// In passthrough the chain starts at a queue (issue #1062), so that is
    /// what the replacing pad has to relink to; run both modes.
    #[test]
    fn a_stream_that_replaces_a_removed_one_takes_over_its_output() {
        let _ = gst::init();
        for decode in [true, false] {
            a_replacing_stream_takes_over_its_output(decode);
        }
    }

    fn a_replacing_stream_takes_over_its_output(decode: bool) {
        let (entry_factory, entry_name) = if decode {
            ("clocksync", "test_clocksync_audio")
        } else {
            ("queue", "test_clocksync_audio_queue")
        };
        let pipeline = gst::Pipeline::new();
        let source = gst::Bin::with_name("source");
        pipeline.add(&source).unwrap();
        let mut state = Arc::try_unwrap(state_with_slots(0, 1)).ok().unwrap();
        state.decode = decode;
        let state = Arc::new(state);
        free_slot_on_pad_removed(source.upcast_ref(), &state, "test");

        let first = ghost_src(&source, "src_0");
        route_pad(
            &pipeline,
            &first,
            &state,
            "test",
            false,
            TrackKind::Audio,
            "",
        );
        assert_eq!(
            peer_factory(&first).as_deref(),
            Some(entry_factory),
            "decode: {}",
            decode
        );

        // The variant switch: the old pad goes, a new one comes.
        source.remove_pad(&first).unwrap();
        let second = ghost_src(&source, "src_3");
        route_pad(
            &pipeline,
            &second,
            &state,
            "test",
            false,
            TrackKind::Audio,
            "",
        );

        assert_eq!(
            peer_factory(&second).as_deref(),
            Some(entry_factory),
            "the replacing stream was discarded instead of taking the free output \
             (decode: {})",
            decode
        );
        let entry = second.peer().and_then(|p| p.parent_element());
        assert_eq!(
            entry.as_ref().map(|e| e.name().to_string()),
            Some(entry_name.to_string()),
            "it has to feed the same chain, so audio_out carries on (decode: {})",
            decode
        );
        if !decode {
            let into = entry
                .and_then(|queue| queue.static_pad("src"))
                .and_then(|src| src.peer())
                .and_then(|p| p.parent_element())
                .map(|e| e.name().to_string());
            assert_eq!(
                into,
                Some("test_clocksync_audio".to_string()),
                "the queue has to feed the slot's clocksync"
            );
        }
        let _ = pipeline.set_state(gst::State::Null);
    }

    /// A track nobody plays gets a fakesink, and on a live stream every
    /// variant switch replaces that track's pad. The fakesink has to go with
    /// its pad, or one more piles up in the pipeline with each switch.
    #[test]
    fn a_discarded_track_takes_its_fakesink_with_it_when_its_pad_goes() {
        let _ = gst::init();
        let pipeline = gst::Pipeline::new();
        let source = gst::Bin::with_name("source");
        pipeline.add(&source).unwrap();
        let state = state_with_slots(0, 0);
        free_slot_on_pad_removed(source.upcast_ref(), &state, "test");
        let count_discards = || {
            pipeline
                .iterate_elements()
                .into_iter()
                .flatten()
                .filter(|e| e.name().contains("_discard_"))
                .count()
        };

        for name in ["src_0", "src_1", "src_2"] {
            let pad = ghost_src(&source, name);
            route_pad(&pipeline, &pad, &state, "test", false, TrackKind::Other, "");
            assert_eq!(peer_factory(&pad).as_deref(), Some("fakesink"));
            assert_eq!(count_discards(), 1);
            source.remove_pad(&pad).unwrap();
            assert_eq!(count_discards(), 0, "{}'s fakesink outlived its pad", name);
        }
        let _ = pipeline.set_state(gst::State::Null);
    }

    fn collection_of(
        streams: &[(&str, gst::StreamType, gst::StreamFlags)],
    ) -> gst::StreamCollection {
        let mut builder = gst::StreamCollection::builder(None);
        for (id, stream_type, flags) in streams {
            builder = builder.stream(gst::Stream::new(Some(id), None, *stream_type, *flags));
        }
        builder.build()
    }

    fn selected(collection: &gst::StreamCollection, videos: usize, audios: usize) -> Vec<String> {
        collection
            .iter()
            .filter(|s| select_stream(collection, s, videos, audios) == 1)
            .map(|s| s.stream_id().unwrap().to_string())
            .collect()
    }

    /// An HLS source may list its default audio rendition after another one -
    /// audio description, a second language. With one audio output decodebin3
    /// has to play the one the source marks as default, not whichever is
    /// listed first.
    #[test]
    fn decodebin3_picks_the_sources_default_tracks_first() {
        let _ = gst::init();
        let (audio, video) = (gst::StreamType::AUDIO, gst::StreamType::VIDEO);
        let (none, select) = (gst::StreamFlags::empty(), gst::StreamFlags::SELECT);
        let collection = collection_of(&[
            ("video", video, select),
            ("described", audio, none),
            ("original", audio, select),
            ("english", audio, none),
            ("subtitles", gst::StreamType::TEXT, select),
        ]);

        assert_eq!(selected(&collection, 1, 1), ["video", "original"]);
        // More outputs: the default first, then the rest as listed.
        assert_eq!(
            selected(&collection, 1, 2),
            ["video", "described", "original"]
        );
        assert_eq!(selected(&collection, 0, 0), Vec::<String>::new());
        // No defaults at all: as listed.
        let plain = collection_of(&[("a", audio, none), ("b", audio, none)]);
        assert_eq!(selected(&plain, 0, 1), ["a"]);
    }

    /// End to end on a real file: two audio tracks with two outputs give each
    /// its own bridge, and playback runs to the end - with either decoder.
    #[test]
    fn each_audio_track_gets_its_own_output_when_there_are_enough() {
        let _ = gst::init();
        let dir = tempfile::tempdir().unwrap();
        let uri = write_two_audio_track_file(dir.path());

        for decoder in [Decoder::Classic, Decoder::Decodebin3] {
            let state = state_with_slots(1, 2);
            let pipeline = create_decode_pipeline(
                "test",
                &state,
                Some(&uri),
                decoder,
                NetworkBuffer::default(),
            )
            .unwrap();
            let msg = play_to_end(&pipeline);
            assert!(
                matches!(msg.view(), gst::MessageView::Eos(_)),
                "{:?}: {:?}",
                decoder,
                msg
            );
            for name in [
                "test_appsink_audio",
                "test_appsink_audio_1",
                "test_appsink_video",
            ] {
                assert!(
                    pipeline.by_name(name).is_some(),
                    "{:?}: {} was not created: each track needs its own bridge",
                    decoder,
                    name
                );
            }
            assert!(
                pipeline.by_name("test_appsink_audio_2").is_none(),
                "there is no third audio track"
            );
        }
    }

    /// Whether urisourcebin has set up a parsebin anywhere in `pipeline`.
    fn has_parsebin(pipeline: &gst::Pipeline) -> bool {
        pipeline
            .iterate_recurse()
            .into_iter()
            .flatten()
            .any(|e| e.factory().is_some_and(|f| f.name() == "parsebin"))
    }

    /// Issue #963: urisourcebin's typefind can find the type while the state
    /// change from READY that started it is still walking urisourcebin's
    /// children, and adding a parsebin then deadlocks against that change.
    /// Typefind has to wait until the change has returned. The change is
    /// stood in for here by marking one as under way on another thread, so
    /// the test does not depend on winning a race.
    #[test]
    fn the_source_waits_for_a_state_change_from_ready_to_return() {
        let _ = gst::init();
        let dir = tempfile::tempdir().unwrap();
        let uri = write_two_audio_track_file(dir.path());

        for passthrough in [false, true] {
            let state = state_with_slots(1, 2);
            let pipeline = if passthrough {
                create_passthrough_pipeline("test", &state, Some(&uri), NetworkBuffer::default())
            } else {
                create_decode_pipeline(
                    "test",
                    &state,
                    Some(&uri),
                    Decoder::Decodebin3,
                    NetworkBuffer::default(),
                )
            }
            .unwrap();
            let other = std::thread::spawn(|| std::thread::current().id())
                .join()
                .unwrap();
            *state.starting.lock().unwrap() = Some(other);

            pipeline.set_state(gst::State::Paused).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(500));
            assert!(
                !has_parsebin(&pipeline),
                "passthrough={}: typefind set up a parsebin while a state change \
                 from READY was still under way",
                passthrough
            );

            *state.starting.lock().unwrap() = None;
            state.starting_cv.notify_all();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !has_parsebin(&pipeline) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(
                has_parsebin(&pipeline),
                "passthrough={}: typefind did not carry on once the state change returned",
                passthrough
            );
            pipeline.set_state(gst::State::Null).unwrap();
        }
    }

    /// In decode mode the internal pipeline asks the flow for its GL context
    /// and gives the flow the one it makes (#1099). A GL decoder in it would
    /// otherwise make a GL context of its own, and its frames would fail at
    /// the flow's first GL converter. The contexts here carry a test value, so
    /// no GL is needed; `mediaplayer_gl_context_test` runs real GL frames.
    #[test]
    fn the_decode_pipeline_shares_the_flows_gl_context() {
        let _ = gst::init();
        const TYPE: &str = "gst.gl.app_context";
        let context = |value: &str| {
            let mut context = gst::Context::new(TYPE, true);
            context
                .get_mut()
                .unwrap()
                .structure_mut()
                .set("value", value);
            context
        };
        let value = |context: Option<gst::Context>| {
            context.and_then(|c| c.structure().get::<String>("value").ok())
        };

        let state = state_with_slots(1, 1);
        let flow = gst::Pipeline::new();
        flow.add(&state.video_appsrcs[0]).unwrap();
        flow.set_context(&context("flow"));
        let internal = create_decode_pipeline(
            "mp",
            &state,
            None,
            Decoder::Decodebin3,
            NetworkBuffer::default(),
        )
        .unwrap();
        let source = internal.by_name("mp_uridecodebin3").unwrap();

        source
            .post_message(
                gst::message::NeedContext::builder(TYPE)
                    .src(&source)
                    .build(),
            )
            .unwrap();
        assert_eq!(
            value(source.context(TYPE)),
            Some("flow".to_string()),
            "the flow answers the decoder's request"
        );

        const MADE: &str = "gst.gl.GLDisplay";
        source
            .post_message(
                gst::message::HaveContext::builder(gst::Context::new(MADE, true))
                    .src(&source)
                    .build(),
            )
            .unwrap();
        assert!(
            flow.context(MADE).is_some(),
            "the flow keeps a GL display the internal pipeline made"
        );
    }

    #[test]
    fn decodebin3_is_the_default_and_classic_stays_on_request() {
        assert_eq!(Decoder::from_property(None), Decoder::Decodebin3);
        assert_eq!(
            Decoder::from_property(Some("decodebin3")),
            Decoder::Decodebin3
        );
        assert_eq!(Decoder::from_property(Some("classic")), Decoder::Classic);
    }

    /// decodebin3 decodes one stream of each type unless it is told which
    /// ones to take, and decoding a track nobody plays is wasted work. With
    /// one audio output it has to decode one audio track - and still play to
    /// the end, which an unhandled second audio pad would stop.
    #[test]
    fn decodebin3_decodes_only_the_tracks_it_has_outputs_for() {
        let _ = gst::init();
        let dir = tempfile::tempdir().unwrap();
        let uri = write_two_audio_track_file(dir.path());

        let state = state_with_slots(1, 1);
        let pipeline = create_decode_pipeline(
            "test",
            &state,
            Some(&uri),
            Decoder::Decodebin3,
            NetworkBuffer::default(),
        )
        .unwrap();
        let msg = play_to_end(&pipeline);
        assert!(matches!(msg.view(), gst::MessageView::Eos(_)), "{:?}", msg);
        assert!(pipeline.by_name("test_appsink_audio").is_some());
        assert!(pipeline.by_name("test_appsink_video").is_some());
        let discarded: Vec<String> = pipeline
            .iterate_elements()
            .into_iter()
            .flatten()
            .map(|e| e.name().to_string())
            .filter(|n| n.contains("_discard_"))
            .collect();
        assert!(
            discarded.is_empty(),
            "the second audio track was decoded only to be thrown away: {:?}",
            discarded
        );
    }

    /// A live stream carries the broadcaster's timeline - SVT's HLS is over a
    /// thousand hours in - and its network stalls now and then. Paced against
    /// that raw running time the clocksync waited a thousand hours, so nothing
    /// came out; and a stall used to leave every later buffer late for good.
    /// Every buffer has to reach the main pipeline on time, stall or not.
    #[test]
    fn a_live_timeline_with_a_stall_plays_on_time_in_the_main_pipeline() {
        let _ = gst::init();
        const CHUNK_MS: u64 = 20;
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("layout", "interleaved")
            .field("rate", 48_000i32)
            .field("channels", 2i32)
            .build();

        // The main pipeline: the slot's appsrc, and a sink that notes when
        // each buffer arrives against what it is stamped with.
        let main = gst::Pipeline::new();
        let out = gst_app::AppSrc::builder()
            .format(gst::Format::Time)
            .is_live(true)
            .build();
        let sink = gst_app::AppSink::builder().sync(false).build();
        main.add_many([out.upcast_ref(), sink.upcast_ref::<gst::Element>()])
            .unwrap();
        out.link(&sink).unwrap();
        let arrivals = Arc::new(Mutex::new(Vec::<(i64, i64)>::new()));
        let main_weak = main.downgrade();
        let arrivals_cb = Arc::clone(&arrivals);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let main = main_weak.upgrade().ok_or(gst::FlowError::Eos)?;
                    let now = main.current_running_time().unwrap().nseconds() as i64;
                    let pts = sample.buffer().unwrap().pts().unwrap().nseconds() as i64;
                    arrivals_cb.lock().unwrap().push((pts, now));
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        // A flow can run on another clock than the internal pipeline's
        // default monotonic one; realtime is 56 years ahead of it.
        let realtime = gst::glib::Object::builder::<gst::SystemClock>()
            .property("clock-type", gst::ClockType::Realtime)
            .build();
        main.use_clock(Some(&realtime));
        main.set_state(gst::State::Playing).unwrap();

        let mut state = Arc::try_unwrap(test_state()).ok().unwrap();
        state.audio_appsrcs = vec![out];
        state.audio_slots = MediaPlayerState::free_slots(1);
        state.timing = Arc::new(timing::Timing::new(100));
        state.main_pipeline.set(Some(&main));
        let state = Arc::new(state);

        // The internal pipeline, fed like a live stream, on the flow's clock
        // as the block runs it.
        let internal = gst::Pipeline::new();
        assert!(state.follow_main_clock(&internal));
        let src = gst_app::AppSrc::builder()
            .format(gst::Format::Time)
            .caps(&caps)
            .build();
        internal.add(&src).unwrap();
        route_pad(
            &internal,
            &src.static_pad("src").unwrap(),
            &state,
            "test",
            true,
            TrackKind::Audio,
            "",
        );
        internal.set_state(gst::State::Playing).unwrap();

        // The stall: nothing for 800 ms, far longer than the 100 ms delay
        // and the 250 ms re-sync threshold.
        const STALL_MS: u64 = 800;
        let start = gst::ClockTime::from_seconds(1000 * 3600);
        // Each push waits for its own deadline from the first, so a sleep
        // that overruns on a busy runner does not push every later buffer
        // back with it.
        let t0 = std::time::Instant::now();
        for i in 0..30u64 {
            let stall = if i >= 15 { STALL_MS } else { 0 };
            let deadline = t0 + std::time::Duration::from_millis(i * CHUNK_MS + stall);
            std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
            let mut buf = gst::Buffer::with_size((48 * CHUNK_MS * 4) as usize).unwrap();
            {
                let b = buf.get_mut().unwrap();
                b.set_pts(start + gst::ClockTime::from_mseconds(i * CHUNK_MS));
                b.set_duration(gst::ClockTime::from_mseconds(CHUNK_MS));
            }
            src.push_buffer(buf).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(400));

        let arrivals = arrivals.lock().unwrap().clone();
        let _ = internal.set_state(gst::State::Null);
        let _ = main.set_state(gst::State::Null);

        assert!(
            arrivals.len() >= 25,
            "only {} of 30 buffers reached the main pipeline",
            arrivals.len()
        );
        // The one buffer that finds the stall goes out early, by the delay.
        // Every buffer must be on time: stamped no earlier than it arrives,
        // less what the bridge itself lets a buffer run late before it
        // re-syncs, and a little for the hop through the main pipeline on a
        // busy CI runner. Without the re-sync, the buffers after the stall
        // are 700 ms late.
        const SLACK_NS: i64 = timing::LATE_RESYNC_NS + 50_000_000;
        for (n, (pts, now)) in arrivals.iter().enumerate() {
            assert!(
                *pts >= now - SLACK_NS,
                "buffer {} arrived {} ms after its time in the main pipeline",
                n,
                (now - pts) / 1_000_000
            );
        }
    }

    /// A buffer with no timestamp must not reach the main pipeline: a
    /// recorder's `qtmux` fails on it with `Buffer has no PTS`, and that error
    /// takes the whole flow down. A buffer with a DTS only is legal encoded
    /// data in passthrough (an MPEG-TS PES between PTS stamps) and must still
    /// cross, placed by its DTS. Drives the real bridge through `route_pad`.
    #[test]
    fn an_unstamped_buffer_never_reaches_the_main_pipeline() {
        let _ = gst::init();
        let caps = gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("layout", "interleaved")
            .field("rate", 48_000i32)
            .field("channels", 2i32)
            .build();

        let main = gst::Pipeline::new();
        let out = gst_app::AppSrc::builder()
            .format(gst::Format::Time)
            .is_live(true)
            .build();
        let sink = gst_app::AppSink::builder().sync(false).build();
        main.add_many([out.upcast_ref(), sink.upcast_ref::<gst::Element>()])
            .unwrap();
        out.link(&sink).unwrap();
        main.set_state(gst::State::Playing).unwrap();

        let mut state = Arc::try_unwrap(test_state()).ok().unwrap();
        state.audio_appsrcs = vec![out];
        state.audio_slots = MediaPlayerState::free_slots(1);
        state.main_pipeline.set(Some(&main));
        let state = Arc::new(state);

        let internal = gst::Pipeline::new();
        assert!(state.follow_main_clock(&internal));
        let src = gst_app::AppSrc::builder()
            .format(gst::Format::Time)
            .caps(&caps)
            .build();
        internal.add(&src).unwrap();
        route_pad(
            &internal,
            &src.static_pad("src").unwrap(),
            &state,
            "test",
            false,
            TrackKind::Audio,
            "",
        );
        // appsrc gives a buffer that has a DTS only its DTS as PTS on the way
        // out. A demuxer in passthrough does not, so take it off again here,
        // ahead of the bridge.
        src.static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, info| {
                if let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_mut() {
                    if buffer.dts().is_some() && buffer.pts() == buffer.dts() {
                        buffer.make_mut().set_pts(gst::ClockTime::NONE);
                    }
                }
                gst::PadProbeReturn::Ok
            });
        internal.set_state(gst::State::Playing).unwrap();

        // (PTS, DTS) in ms: stamped, neither, DTS only, stamped.
        let pushes = [
            (Some(0u64), None),
            (None, None),
            (None, Some(20u64)),
            (Some(40), None),
        ];
        for (pts, dts) in pushes {
            let mut buf = gst::Buffer::with_size(48 * 20 * 4).unwrap();
            {
                let b = buf.get_mut().unwrap();
                b.set_pts(pts.map(gst::ClockTime::from_mseconds));
                b.set_dts(dts.map(gst::ClockTime::from_mseconds));
                b.set_duration(gst::ClockTime::from_mseconds(20));
            }
            src.push_buffer(buf).unwrap();
        }

        let mut arrived = Vec::new();
        while let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(500)) {
            let buffer = sample.buffer().unwrap();
            arrived.push((buffer.pts(), buffer.dts()));
        }
        let _ = internal.set_state(gst::State::Null);
        let _ = main.set_state(gst::State::Null);

        assert!(
            arrived
                .iter()
                .all(|(pts, dts)| pts.is_some() || dts.is_some()),
            "a buffer with no timestamp reached the main pipeline: {:?}",
            arrived
        );
        assert_eq!(
            arrived.len(),
            3,
            "the stamped and the DTS-only buffers must all arrive: {:?}",
            arrived
        );
        let (_, dts) = arrived[1];
        assert!(
            dts.is_some(),
            "the DTS-only buffer must keep its DTS: {:?}",
            arrived
        );
        assert!(
            arrived[0].0 < dts && dts < arrived[2].0,
            "the DTS-only buffer must be placed between its neighbours: {:?}",
            arrived
        );
    }

    /// A file switch takes the internal pipeline through READY and back, which
    /// gave it a new base time while the clocksync offset still counted from
    /// the old one: after the switch one frame came through, then nothing for
    /// seconds, and the encoders downstream reported buffer age. Playback has
    /// to carry on, on time, after a switch - audio and video both, on a flow
    /// whose clock is not the internal pipeline's default one.
    #[test]
    fn playback_carries_on_in_time_after_a_file_switch() {
        for decoder in [Decoder::Classic, Decoder::Decodebin3] {
            file_switch_keeps_time(decoder);
        }
    }

    fn file_switch_keeps_time(decoder: Decoder) {
        let _ = gst::init();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("av.mkv");
        let writer = file_writer(
            "matroskamux name=mux ! filesink name=out \
             videotestsrc num-buffers=100 ! video/x-raw,format=I420,width=64,height=48,framerate=25/1 ! mux. \
             audiotestsrc num-buffers=200 samplesperbuffer=960 ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! mux.",
            &path,
        );
        writer.set_state(gst::State::Playing).unwrap();
        writer
            .bus()
            .unwrap()
            .timed_pop_filtered(gst::ClockTime::from_seconds(20), &[gst::MessageType::Eos])
            .expect("writing the test file finishes");
        writer.set_state(gst::State::Null).unwrap();
        let uri = super::super::file_uri(&path);

        // The flow, on a realtime clock, with a sink per output that notes
        // when each buffer arrives against what it is stamped with.
        let main = gst::Pipeline::new();
        let realtime = gst::glib::Object::builder::<gst::SystemClock>()
            .property("clock-type", gst::ClockType::Realtime)
            .build();
        main.use_clock(Some(&realtime));
        let arrivals = Arc::new(Mutex::new(Vec::<(&str, i64, i64)>::new()));
        let mut outs = Vec::new();
        for kind in ["video", "audio"] {
            let out = gst_app::AppSrc::builder()
                .format(gst::Format::Time)
                .is_live(true)
                .build();
            let sink = gst_app::AppSink::builder().sync(false).build();
            main.add_many([out.upcast_ref(), sink.upcast_ref::<gst::Element>()])
                .unwrap();
            out.link(&sink).unwrap();
            let main_weak = main.downgrade();
            let arrivals = Arc::clone(&arrivals);
            sink.set_callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |s| {
                        let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                        let main = main_weak.upgrade().ok_or(gst::FlowError::Eos)?;
                        let now = main.current_running_time().unwrap().nseconds() as i64;
                        let pts = sample.buffer().unwrap().pts().unwrap().nseconds() as i64;
                        arrivals.lock().unwrap().push((kind, pts, now));
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
            outs.push(out);
        }
        // No wait for PLAYING: the sinks cannot complete it before the internal
        // pipeline below feeds them, so it would only ever time out.
        main.set_state(gst::State::Playing).unwrap();

        let mut state = Arc::try_unwrap(test_state()).ok().unwrap();
        state.audio_appsrcs = vec![outs.pop().unwrap()];
        state.video_appsrcs = vec![outs.pop().unwrap()];
        state.video_slots = MediaPlayerState::free_slots(1);
        state.audio_slots = MediaPlayerState::free_slots(1);
        state.timing = Arc::new(timing::Timing::new(200));
        state.main_pipeline.set(Some(&main));
        let state = Arc::new(state);
        let internal = create_decode_pipeline(
            "test",
            &state,
            Some(&uri),
            decoder,
            NetworkBuffer::default(),
        )
        .unwrap();
        *state.internal_pipeline.write().unwrap() = Some(internal.clone());
        state.set_playlist(vec![uri.clone(), uri]);
        // Start as the block does. One change straight to PLAYING races the
        // source setting up: decodebin3's video branch then got FLUSHING and
        // its pad never appeared, so the flow's sinks held the audio until the
        // next file (#1874).
        state.start_with_flow();

        std::thread::sleep(std::time::Duration::from_millis(1000));
        let switched_at = main.current_running_time().unwrap().nseconds() as i64;
        state.goto(1).unwrap();
        let returned_at = main.current_running_time().unwrap().nseconds() as i64;
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let _ = internal.set_state(gst::State::Null);
        let _ = main.set_state(gst::State::Null);

        let arrivals = arrivals.lock().unwrap().clone();
        // What a failure needs to say: what each output got on either side
        // of the switch, and every buffer that was late, with when the bridge
        // pushed it, which shows whether it was held before or after that.
        let report = || {
            const MS: i64 = 1_000_000;
            let pushes: Vec<_> = state.timing.pushes.kept().collect();
            let mut text = format!(
                "switch from {} to {} ms, offset after it {:?} ms",
                switched_at / MS,
                returned_at / MS,
                state.timing.sync_offset().map(|o| o / MS),
            );
            for kind in ["video", "audio"] {
                let of_kind = || arrivals.iter().filter(|(k, _, _)| *k == kind);
                text += &format!(
                    "\n{}: {} buffers before the switch, {} after, first (pts, arrival) {:?} ms",
                    kind,
                    of_kind().filter(|(_, _, now)| *now <= switched_at).count(),
                    of_kind().filter(|(_, _, now)| *now > switched_at).count(),
                    of_kind().next().map(|(_, pts, now)| (pts / MS, now / MS)),
                );
            }
            for (kind, pts, now) in &arrivals {
                if now - pts <= timing::LATE_RESYNC_NS {
                    continue;
                }
                text += &format!("\nlate: {} pts {} arrived {}", kind, pts / MS, now / MS);
                let video = *kind == "video";
                match pushes.iter().find(|p| p.video == video && p.pts == *pts) {
                    Some(p) => {
                        text += &format!(
                            ", bridge pushed it at {} ({} ms after its pts, {} ms before arrival)",
                            p.at / MS,
                            (p.at - p.pts) / MS,
                            (now - p.at) / MS,
                        );
                    }
                    None => text += ", no bridge push recorded",
                }
            }
            // A buffer the bridge got very late is re-stamped, so it does not
            // show as late above; and one the appsrc refused never arrives.
            for p in &pushes {
                if p.resynced_after.is_some() || !p.accepted {
                    text += &format!(
                        "\nbridge: {} pts {} pushed {}, re-synced after {:?} ms, accepted {}",
                        if p.video { "video" } else { "audio" },
                        p.pts / MS,
                        p.at / MS,
                        p.resynced_after.map(|l| l / MS),
                        p.accepted,
                    );
                }
            }
            // Every audio push: the main clock time the bridge pushed it at.
            let audio: Vec<_> = pushes
                .iter()
                .filter(|p| !p.video)
                .map(|p| (p.pts / MS, p.at / MS))
                .collect();
            text += &format!(
                "\n{} pushes; audio (pts, pushed) ms: {:?}",
                state.timing.pushes.total(),
                audio,
            );
            text
        };
        for kind in ["video", "audio"] {
            let after = arrivals
                .iter()
                .filter(|(k, _, now)| *k == kind && *now > switched_at)
                .count();
            // 1.5 s after the switch, less the 200 ms delay: about 32 video
            // frames and 65 audio buffers.
            let expected = if kind == "video" { 20 } else { 40 };
            assert!(
                after >= expected,
                "{:?}: only {} {} buffers in 1.5 s after the switch\n{}",
                decoder,
                after,
                kind,
                report()
            );
        }
        // What the bridge lets a buffer run late before it re-syncs, and a
        // little for the hop through the flow on a busy CI runner. The bug
        // this guards left seconds of silence after the switch.
        const SLACK_NS: i64 = timing::LATE_RESYNC_NS + 50_000_000;
        for (kind, pts, now) in &arrivals {
            assert!(
                *pts >= now - SLACK_NS,
                "{:?}: a {} buffer arrived {} ms after its time in the flow\n{}",
                decoder,
                kind,
                (now - pts) / 1_000_000,
                report()
            );
        }
    }

    #[test]
    fn decode_pipeline_disables_hdrext_aggregation() {
        let _ = gst::init();
        if !rtp_hdrext::is_supported() {
            // GStreamer < 1.24: aggregation does not exist, so neither does the bug.
            return;
        }
        for decoder in [Decoder::Classic, Decoder::Decodebin3] {
            let state = test_state();
            let pipeline =
                create_decode_pipeline("test", &state, None, decoder, NetworkBuffer::default())
                    .unwrap();
            assert_hdrext_disabled_on_late_depayloader(&pipeline);
        }
    }

    #[test]
    fn passthrough_pipeline_disables_hdrext_aggregation() {
        let _ = gst::init();
        if !rtp_hdrext::is_supported() {
            return;
        }
        let state = test_state();
        let pipeline =
            create_passthrough_pipeline("test", &state, None, NetworkBuffer::default()).unwrap();
        assert_hdrext_disabled_on_late_depayloader(&pipeline);
    }

    /// An https stream on a host without a GIO TLS backend fails with only
    /// `Internal data stream error`; the operator is told why (issue #1079).
    #[test]
    fn an_https_failure_without_tls_names_the_missing_tls_backend() {
        let url = "https://example.com/live/index.m3u8";
        let error = "Internal data stream error.";
        let without = internal_error_text(Some(url), error, None, false);
        assert!(without.contains(url), "{}", without);
        assert!(without.contains(error), "{}", without);
        assert!(
            without.contains(crate::gst::tls::NO_TLS_HINT),
            "{}",
            without
        );

        for text in [
            internal_error_text(Some(url), error, None, true),
            internal_error_text(Some("http://example.com/index.m3u8"), error, None, false),
            internal_error_text(Some("clip.mp4"), error, None, false),
        ] {
            assert!(!text.contains("TLS"), "{}", text);
        }
    }

    /// The reason in an internal error's debug string reaches the event, with
    /// the passphrase masked there and in the file's address (#1766).
    #[test]
    fn an_internal_error_reaches_the_event_with_its_reason_masked() {
        gst::init().unwrap();
        static MAIN_LOOP: std::sync::Once = std::sync::Once::new();
        MAIN_LOOP.call_once(crate::gst::start_glib_main_loop);

        let state = test_state();
        state.playlist.write().unwrap().files =
            vec!["srt://192.0.2.1:9000?passphrase=hunter2-file".to_string()];
        let events = EventBroadcaster::default();
        let mut rx = events.subscribe();
        let pipeline = gst::Pipeline::new();
        watch_internal_bus(
            &pipeline,
            state,
            uuid::Uuid::new_v4(),
            "player".to_string(),
            events,
        );
        pipeline
            .bus()
            .unwrap()
            .post(
                gst::message::Error::builder(gst::StreamError::Failed, "boom.")
                    .debug("open srt://192.0.2.1:9000?passphrase=hunter2-why: refused")
                    .build(),
            )
            .unwrap();

        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let error = loop {
            match rx.try_recv() {
                Ok(StromEvent::PipelineError { error, .. }) => break error,
                _ => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
            assert!(std::time::Instant::now() < until, "no PipelineError");
        };
        assert_eq!(
            error,
            "Media Player could not play srt://192.0.2.1:9000?passphrase=***: \
             boom: open srt://192.0.2.1:9000?passphrase=***: refused"
        );
    }

    /// A clocksync takes its clock from the pipeline when it is added, and one
    /// without a clock lets a new stream through at decode speed.
    #[test]
    fn an_element_added_before_the_first_play_has_the_flow_clock() {
        let _ = gst::init();
        let main = gst::Pipeline::new();
        main.set_state(gst::State::Playing).unwrap();
        main.state(gst::ClockTime::from_seconds(5)).0.unwrap();
        let state = test_state();
        state.main_pipeline.set(Some(&main));

        let internal = gst::Pipeline::new();
        assert!(state.follow_main_clock(&internal));
        let clocksync = gst::ElementFactory::make("clocksync").build().unwrap();
        internal.add(&clocksync).unwrap();

        assert!(clocksync.clock().is_some());
        assert_eq!(clocksync.base_time(), main.base_time());
        main.set_state(gst::State::Null).unwrap();
    }

    /// The first load of a player that has not had the flow's clock yet: the
    /// bridge chain the source brings up on its way to PAUSED needs it then,
    /// not only once the pipeline is told to play.
    #[test]
    fn a_first_load_gives_the_bridge_chain_the_flow_clock() {
        let _ = gst::init();
        let dir = tempfile::tempdir().unwrap();
        let clip = dir.path().join("a.wav");
        let writer = gst::parse::launch(
            "audiotestsrc num-buffers=50 ! audio/x-raw,rate=48000 ! wavenc ! filesink name=out",
        )
        .unwrap();
        writer
            .downcast_ref::<gst::Bin>()
            .unwrap()
            .by_name("out")
            .unwrap()
            .set_property("location", &clip);
        writer.set_state(gst::State::Playing).unwrap();
        writer
            .bus()
            .unwrap()
            .timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Eos])
            .expect("writing the clip finishes");
        writer.set_state(gst::State::Null).unwrap();

        let main = gst::Pipeline::new();
        main.set_state(gst::State::Playing).unwrap();
        main.state(gst::ClockTime::from_seconds(5)).0.unwrap();
        let mut state = Arc::into_inner(test_state()).unwrap();
        state.audio_appsrcs = vec![gst_app::AppSrc::builder().build()];
        state.audio_slots = MediaPlayerState::free_slots(1);
        let state = Arc::new(state);
        state.main_pipeline.set(Some(&main));
        let internal = create_decode_pipeline(
            "first-load",
            &state,
            None,
            Decoder::Decodebin3,
            NetworkBuffer::default(),
        )
        .unwrap();
        *state.internal_pipeline.write().unwrap() = Some(internal.clone());

        // Read as the element is added: a later `set_clock` on the pipeline
        // would reach it too.
        let (tx, rx) = std::sync::mpsc::channel();
        internal.connect_element_added(move |_, element| {
            if element.factory().is_some_and(|f| f.name() == "clocksync") {
                let _ = tx.send((element.clock().is_some(), element.base_time()));
            }
        });
        state.set_playlist(vec![gst::glib::filename_to_uri(&clip, None)
            .unwrap()
            .to_string()]);
        state.goto(0).unwrap();

        let (has_clock, base_time) = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the bridge chain was built");
        assert!(has_clock, "the clocksync was added without a clock");
        assert_eq!(base_time, main.base_time());
        state.shutdown();
        main.set_state(gst::State::Null).unwrap();
    }

    /// An appsink that gets no further buffer must not stay PLAYING, pending
    /// PAUSED (#1469).
    #[test]
    fn a_pause_completes_when_no_further_buffer_arrives() {
        let _ = gst::init();
        let state = test_state();
        let pipeline = gst::Pipeline::new();
        let src = gst_app::AppSrc::builder().format(gst::Format::Time).build();
        let sink = gst_app::AppSink::builder().sync(false).build();
        pipeline
            .add_many([src.upcast_ref::<gst::Element>(), sink.upcast_ref()])
            .unwrap();
        src.link(&sink).unwrap();
        *state.internal_pipeline.write().unwrap() = Some(pipeline.clone());

        pipeline.set_state(gst::State::Paused).unwrap();
        let mut buffer = gst::Buffer::with_size(4).unwrap();
        buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
        src.push_buffer(buffer).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(5)).0.unwrap();
        assert_eq!(sink.current_state(), gst::State::Playing);

        state.pause().unwrap();
        assert_eq!(sink.current_state(), gst::State::Paused);
        assert_eq!(sink.pending_state(), gst::State::VoidPending);
        assert!(
            sink.property::<bool>("async"),
            "only the pause is synchronous"
        );
        state.shutdown();
    }

    /// A pipeline that gains a sink while playing loses its state, and a pause
    /// sent then only changes its target.
    #[test]
    fn a_pause_after_a_late_link_reaches_every_appsink() {
        let _ = gst::init();
        let mut state = Arc::into_inner(test_state()).unwrap();
        state.video_appsrcs = vec![gst_app::AppSrc::builder().build()];
        state.audio_appsrcs = vec![gst_app::AppSrc::builder().build()];
        state.video_slots = MediaPlayerState::free_slots(1);
        state.audio_slots = MediaPlayerState::free_slots(1);
        state.sync = false;
        let state = Arc::new(state);
        let pipeline = gst::Pipeline::new();
        *state.internal_pipeline.write().unwrap() = Some(pipeline.clone());

        let link = |factory: &str, kind: TrackKind| {
            let bin = gst::parse::bin_from_description(factory, true).unwrap();
            pipeline.add(&bin).unwrap();
            let pad = bin.static_pad("src").unwrap();
            let hold = pad
                .add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
                    gst::PadProbeReturn::Ok
                })
                .unwrap();
            bin.sync_state_with_parent().unwrap();
            route_pad(&pipeline, &pad, &state, "late", false, kind, "");
            pad.remove_probe(hold);
        };
        link("audiotestsrc", TrackKind::Audio);
        pipeline.set_state(gst::State::Playing).unwrap();
        pipeline.state(gst::ClockTime::from_seconds(5)).0.unwrap();

        link("videotestsrc", TrackKind::Video);
        state.pause().unwrap();
        pipeline.state(gst::ClockTime::from_seconds(5)).0.unwrap();

        for sink in pipeline
            .iterate_elements()
            .into_iter()
            .flatten()
            .filter(|e| e.is::<gst_app::AppSink>())
        {
            assert_eq!(sink.current_state(), gst::State::Paused, "{}", sink.name());
        }
        state.shutdown();
    }

    /// A `play` while a bridge waits for room in an appsink callback, under
    /// the preroll lock that PAUSED to PLAYING needs (#1869, #1852). The wait
    /// is in the preroll callback here: there it holds that lock in a PAUSED
    /// pipeline every time, which a player's `new_sample` only does by a race.
    ///
    /// Repeated on fresh pipelines, as a stall-recovery test is (`CLAUDE.md`).
    /// The scenarios run on a thread of their own: `set_state` and `play` have
    /// no timeout, so a hung one is left behind and the test names its cycle
    /// and stage.
    #[test]
    fn play_returns_while_a_bridge_waits_under_the_preroll_lock() {
        use std::io::Write as _;
        use std::time::Duration;

        const CYCLES: u32 = 30;

        /// What the scenario thread tells the test thread.
        enum Step {
            Ready,
            Played(Result<(), String>),
            /// The internal pipeline's current and pending state after `play`.
            State(gst::State, gst::State),
            TornDown,
        }

        fn report(line: &str) {
            // Written directly, so that libtest does not capture it.
            let _ = writeln!(
                std::io::stderr(),
                "play_returns_while_a_bridge_waits_under_the_preroll_lock: {line}"
            );
        }

        let stage = Arc::new(std::sync::Mutex::new((0, "not started")));
        let (step_tx, steps) = std::sync::mpsc::channel();
        let scenario_stage = Arc::clone(&stage);
        std::thread::spawn(move || {
            gst::init().unwrap();
            for cycle in 1..=CYCLES {
                let at = |name: &'static str| {
                    *scenario_stage.lock().unwrap() = (cycle, name);
                    report(&format!("cycle {cycle}: {name}"));
                };
                at("setup");
                let state = test_state();

                // An output appsrc that stays full: its pad is blocked.
                let main = gst::Pipeline::new();
                let appsrc = gst_app::AppSrc::builder().max_bytes(16).build();
                let fakesink = gst::ElementFactory::make("fakesink")
                    .property("async", false)
                    .build()
                    .unwrap();
                main.add_many([appsrc.upcast_ref::<gst::Element>(), &fakesink])
                    .unwrap();
                appsrc.link(&fakesink).unwrap();
                appsrc
                    .static_pad("src")
                    .unwrap()
                    .add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
                        gst::PadProbeReturn::Ok
                    });
                at("main pipeline to PLAYING");
                main.set_state(gst::State::Playing).unwrap();
                at("pushing buffers");
                for _ in 0..3 {
                    appsrc
                        .push_buffer(gst::Buffer::with_size(64).unwrap())
                        .unwrap();
                }
                state.main_pipeline.set(Some(&main));

                let internal = gst::Pipeline::new();
                let source = gst::ElementFactory::make("videotestsrc")
                    .property("num-buffers", 1i32)
                    .build()
                    .unwrap();
                let appsink = gst_app::AppSink::builder().build();
                appsink.set_property("async", false);
                // Nothing pulls from this appsink. By default it would then hold
                // the preroll lock at EOS for good, and `play` would hang on that.
                appsink.set_property("wait-on-eos", false);
                internal
                    .add_many([&source, appsink.upcast_ref::<gst::Element>()])
                    .unwrap();
                source.link(&appsink).unwrap();
                let (waiting_tx, waiting) = std::sync::mpsc::channel();
                let appsrc_weak = appsrc.downgrade();
                let backpressure = Arc::clone(&state.backpressure);
                let is_paused = Arc::clone(&state.is_paused);
                appsink.set_callbacks(
                    gst_app::AppSinkCallbacks::builder()
                        .new_preroll(move |sink| {
                            let appsrc = appsrc_weak.upgrade().ok_or(gst::FlowError::Eos)?;
                            let pad = sink.static_pad("sink").ok_or(gst::FlowError::Error)?;
                            report("preroll callback: waiting for room");
                            let _ = waiting_tx.send(());
                            backpressure.wait_for_room(&appsrc, &pad, &is_paused);
                            report("preroll callback: the wait ended");
                            Ok(gst::FlowSuccess::Ok)
                        })
                        .build(),
                );
                at("internal pipeline to PAUSED");
                internal.set_state(gst::State::Paused).unwrap();
                *state.internal_pipeline.write().unwrap() = Some(internal.clone());
                at("waiting for preroll");
                waiting
                    .recv_timeout(Duration::from_secs(10))
                    .expect("the appsink prerolled");

                at("play");
                let _ = step_tx.send(Step::Ready);
                let result = state.play();
                at("play returned");
                let _ = step_tx.send(Step::Played(result));
                at("reading the internal pipeline state");
                let (_, current, pending) = internal.state(gst::ClockTime::from_seconds(5));
                let _ = step_tx.send(Step::State(current, pending));

                at("release");
                state.backpressure.release_for_good();
                at("internal pipeline to NULL");
                internal.set_state(gst::State::Null).unwrap();
                at("main pipeline to NULL");
                main.set_state(gst::State::Null).unwrap();
                at("torn down");
                let _ = step_tx.send(Step::TornDown);
            }
        });

        for cycle in 1..=CYCLES {
            let next = |bound: Duration, failure: &str| {
                steps.recv_timeout(bound).unwrap_or_else(|e| {
                    let (at_cycle, stage) = *stage.lock().unwrap();
                    panic!(
                        "cycle {cycle}: {failure}: {e}, last stage \"{stage}\" of cycle {at_cycle}"
                    )
                })
            };
            let Step::Ready = next(Duration::from_secs(60), "the setup did not finish") else {
                panic!("the scenario skipped the setup step");
            };
            let Step::Played(result) = next(Duration::from_secs(10), "play did not return") else {
                panic!("the scenario skipped the play step");
            };
            result.expect("play failed");
            let Step::State(current, pending) =
                next(Duration::from_secs(10), "the state read did not return")
            else {
                panic!("the scenario skipped the state step");
            };
            // `play` also returns `Ok` when it only prerolls, without the change
            // to PLAYING that this test is about.
            assert!(
                current == gst::State::Playing || pending == gst::State::Playing,
                "play did not take the internal pipeline to PLAYING: {current:?}, pending {pending:?}"
            );
            let Step::TornDown = next(
                Duration::from_secs(60),
                "play returned, but the teardown hung",
            ) else {
                panic!("the scenario skipped the teardown step");
            };
        }
    }
}
