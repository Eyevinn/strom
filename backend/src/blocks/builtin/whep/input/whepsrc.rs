//! WHEP Input using the stable `whepsrc`.

use crate::blocks::{
    set_ice_transport_policy, BlockBuildContext, BlockBuildError, BlockBuildResult,
};
use crate::gst::whep_probe;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use strom_types::{block::*, element::ElementPadRef, PropertyValue};
use tracing::{debug, error, info, warn};

use super::reconnect::{supervise, watch_webrtcbin, FlowState, Session, SessionWatch};
use super::stream::{get_pipeline_from_element, setup_stream_with_caps_detection};
use super::video::{build_video_slots, VideoSlots};
use crate::blocks::builtin::webrtc_props::parse_drop_on_latency;

/// Build using the stable whepsrc implementation
pub(super) fn build_whepsrc(
    instance_id: &str,
    properties: &HashMap<String, PropertyValue>,
    ctx: &BlockBuildContext,
) -> Result<BlockBuildResult, BlockBuildError> {
    info!("Building WHEP Input using whepsrc (stable)");

    // Get required WHEP endpoint
    let whep_endpoint = properties
        .get("whep_endpoint")
        .and_then(|v| {
            if let PropertyValue::String(s) = v {
                let trimmed = s.trim().to_string();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            } else {
                None
            }
        })
        .ok_or_else(|| {
            BlockBuildError::InvalidProperty("whep_endpoint property required".to_string())
        })?;

    // Get optional auth token
    let auth_token = properties.get("auth_token").and_then(|v| {
        if let PropertyValue::String(s) = v {
            if s.is_empty() {
                None
            } else {
                Some(s.clone())
            }
        } else {
            None
        }
    });

    // Get ICE servers from application config
    let stun_server = ctx.stun_server();
    let turn_server = ctx.turn_server();
    let ice_transport_policy = ctx.resolve_ice_transport_policy(properties);

    // Get mixer latency (default 30ms - lower than default 200ms for lower latency)
    let mixer_latency_ms = properties
        .get("mixer_latency_ms")
        .and_then(|v| {
            if let PropertyValue::Int(i) = v {
                Some(*i as u64)
            } else {
                None
            }
        })
        .unwrap_or(30);

    // Get jitterbuffer latency (default 200ms is GStreamer's webrtcbin default)
    let jitterbuffer_latency_ms = properties
        .get("jitterbuffer_latency_ms")
        .and_then(|v| {
            if let PropertyValue::Int(i) = v {
                Some(*i as u32)
            } else {
                None
            }
        })
        .unwrap_or(DEFAULT_JITTERBUFFER_LATENCY_MS as u32);
    let drop_on_latency = parse_drop_on_latency(properties);

    // Create namespaced element IDs
    let instance_id_owned = instance_id.to_string();
    let whepsrc_id = format!("{}:whepsrc", instance_id);
    let liveadder_id = format!("{}:liveadder", instance_id);
    let capsfilter_id = format!("{}:capsfilter", instance_id);
    let output_audioconvert_id = format!("{}:output_audioconvert", instance_id);
    let output_audioresample_id = format!("{}:output_audioresample", instance_id);

    // Create liveadder - this is our always-present mixer for dynamic audio streams
    // force-live=true: operate in live mode and aggregate on timeout even without upstream live sources
    // start-time-selection=first: use the first buffer's timestamp as start time (essential for PTP clocks)
    //   Without this, liveadder defaults to start-time=0, but PTP clock running time is billions of ns
    let liveadder = gst::ElementFactory::make("liveadder")
        .name(&liveadder_id)
        .property("latency", mixer_latency_ms as u32)
        .property("force-live", true)
        .property_from_str("start-time-selection", "first")
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("liveadder: {}", e)))?;
    crate::gst::aggregator_qos::report_late_input_drops(&liveadder);

    // Set min-upstream-latency so liveadder accounts for jitterbuffer buffering delay
    if liveadder.find_property("min-upstream-latency").is_some() {
        let min_upstream_ns = jitterbuffer_latency_ms as u64 * 1_000_000;
        liveadder.set_property(
            "min-upstream-latency",
            min_upstream_ns * gst::ClockTime::NSECOND,
        );
        info!(
            "WHEP Input (whepsrc): Set min-upstream-latency={}ms on liveadder",
            jitterbuffer_latency_ms
        );
    }

    // Create capsfilter to enforce 48kHz stereo audio after liveadder
    let caps = gst::Caps::builder("audio/x-raw")
        .field("rate", 48000i32)
        .field("channels", 2i32)
        .build();
    let capsfilter = gst::ElementFactory::make("capsfilter")
        .name(&capsfilter_id)
        .property("caps", &caps)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("capsfilter: {}", e)))?;

    // Create output audio processing chain
    let output_audioconvert = gst::ElementFactory::make("audioconvert")
        .name(&output_audioconvert_id)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("output_audioconvert: {}", e)))?;

    let output_audioresample = gst::ElementFactory::make("audioresample")
        .name(&output_audioresample_id)
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("output_audioresample: {}", e)))?;

    // Video output slots (none unless num_video_tracks is set)
    let (video_elements, video_links, video_slots) =
        build_video_slots(instance_id, properties, ctx)?;

    // Counter for unique element naming. It keeps counting across sessions, so
    // a rebuilt session never reuses the name of a stream of the old one.
    let stream_counter = Arc::new(AtomicUsize::new(0));

    let watch = SessionWatch::new();
    let config = Arc::new(SessionConfig {
        instance_id: instance_id_owned,
        whepsrc_id: whepsrc_id.clone(),
        whep_endpoint,
        auth_token,
        stun_server,
        turn_server,
        ice_transport_policy,
        jitterbuffer_latency_ms,
        drop_on_latency,
        liveadder: liveadder.downgrade(),
        video_slots,
        stream_counter,
        watch: Arc::clone(&watch),
    });

    // The flow's pipeline manager keeps a strong reference to every element a
    // block returns for as long as the flow lives. The block therefore returns
    // a stable bin under the whepsrc id and the session whepsrc lives inside
    // it: a lost session is replaced within the bin, and the replaced whepsrc
    // is finalized instead of being kept by the manager.
    let wrapper = gst::Bin::builder().name(&whepsrc_id).build();

    // whepsrc owns the webrtcbin it builds, which reports the session state.
    let whepsrc = make_session(&config, 0, &wrapper)?;
    wrapper
        .add(&whepsrc)
        .map_err(|e| BlockBuildError::ElementCreation(format!("whepsrc: {}", e)))?;

    // A lost session is rebuilt in place while the flow runs (#1356). The
    // supervisor starts with the flow, after the block is linked and before
    // the pipeline leaves NULL, and ends when the flow stops.
    let session = WhepSession {
        config: Arc::clone(&config),
        wrapper: wrapper.downgrade(),
        current: whepsrc.downgrade(),
        pipeline: None,
        started: false,
    };
    let watch_for_thread = Arc::clone(&watch);
    let label = format!("WHEP Input '{}'", config.instance_id);
    ctx.register_element_setup(Box::new(move |_flow_id, _events| {
        let spawned = std::thread::Builder::new()
            .name("whep-reconnect".to_string())
            .spawn(move || supervise(watch_for_thread, label, session));
        if let Err(e) = spawned {
            error!(
                "WHEP Input: could not start the reconnect supervisor: {}",
                e
            );
        }
    }));
    ctx.register_stop_drain(Box::new(move || watch.stop()));

    debug!(
        "WHEP Input (whepsrc stable) configured: endpoint={}, stun={:?}, has_turn={}, ice_transport_policy={}",
        crate::client_auth::redact_url(&config.whep_endpoint),
        config.stun_server,
        config.turn_server.is_some(),
        config.ice_transport_policy
    );

    // Internal links: liveadder -> capsfilter -> audioconvert -> audioresample
    // Note: No silence generator - using force-live=true on liveadder instead
    // WHEP audio streams are linked dynamically via pad-added callback
    let mut internal_links = vec![
        (
            ElementPadRef::pad(&liveadder_id, "src"),
            ElementPadRef::pad(&capsfilter_id, "sink"),
        ),
        (
            ElementPadRef::pad(&capsfilter_id, "src"),
            ElementPadRef::pad(&output_audioconvert_id, "sink"),
        ),
        (
            ElementPadRef::pad(&output_audioconvert_id, "src"),
            ElementPadRef::pad(&output_audioresample_id, "sink"),
        ),
    ];

    let mut elements = vec![
        (whepsrc_id, wrapper.upcast::<gst::Element>()),
        (liveadder_id, liveadder),
        (capsfilter_id, capsfilter),
        (output_audioconvert_id, output_audioconvert),
        (output_audioresample_id, output_audioresample),
    ];
    elements.extend(video_elements);
    internal_links.extend(video_links);

    Ok(BlockBuildResult {
        elements,
        internal_links,
        bus_message_handler: None,
        pad_properties: HashMap::new(),
    })
}

/// What a whepsrc session is built from; kept so a lost session can be built
/// again. Holds no strong reference to a GStreamer element.
struct SessionConfig {
    instance_id: String,
    whepsrc_id: String,
    /// May carry a token: never log it as it is.
    whep_endpoint: String,
    auth_token: Option<String>,
    stun_server: Option<String>,
    turn_server: Option<String>,
    ice_transport_policy: String,
    jitterbuffer_latency_ms: u32,
    drop_on_latency: bool,
    liveadder: gst::glib::WeakRef<gst::Element>,
    video_slots: Arc<VideoSlots>,
    stream_counter: Arc<AtomicUsize>,
    watch: Arc<SessionWatch>,
}

/// Build one whepsrc, configured and wired to the block's output chain through
/// its `pad-added` handler. `generation` is the session number the state
/// watchers report as. Each pad the whepsrc adds is ghosted on `wrapper`, the
/// stable bin the block exposes, and the stream is set up on the ghost pad.
/// The caller adds the returned element to `wrapper`.
fn make_session(
    cfg: &SessionConfig,
    generation: u64,
    wrapper: &gst::Bin,
) -> Result<gst::Element, BlockBuildError> {
    let jitterbuffer_latency_ms = cfg.jitterbuffer_latency_ms;
    let drop_on_latency = cfg.drop_on_latency;

    // Create whepsrc element (stable - direct properties)
    let whepsrc = gst::ElementFactory::make("whepsrc")
        .name(format!("{}_session_{}", cfg.whepsrc_id, generation))
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("whepsrc: {}", e)))?;

    // Set properties directly on whepsrc (no signaller child)
    whepsrc.set_property("whep-endpoint", &cfg.whep_endpoint);
    // Explicitly clear defaults when not configured,
    // since whepsrc defaults to stun://stun.l.google.com:19302
    match cfg.stun_server {
        Some(ref stun) => whepsrc.set_property("stun-server", stun),
        None => whepsrc.set_property("stun-server", None::<&str>),
    }
    if let Some(ref turn) = cfg.turn_server {
        whepsrc.set_property("turn-server", turn);
    }

    // whepsrc owns the webrtcbin it builds and forwards this to it, so setting
    // it here beats hooking the child: it lands before the element leaves NULL,
    // which is the state webrtcbin requires for this property.
    set_ice_transport_policy(&whepsrc, &cfg.ice_transport_policy, "WHEP Input (whepsrc)");

    if let Some(token) = &cfg.auth_token {
        whepsrc.set_property("auth-token", token);
    }

    // Set jitterbuffer latency on the internal webrtcbin.
    // webrtcbin is created during whepsrc construction, so we must iterate
    // existing children. We also install deep-element-added for any future additions.
    if let Ok(bin) = whepsrc.clone().downcast::<gst::Bin>() {
        // Set on already-existing children (webrtcbin and its internal rtpbin)
        for element in bin.iterate_recurse().into_iter().flatten() {
            let name = element.name();
            if name.starts_with("webrtcbin") && element.has_property("latency") {
                element.set_property("latency", jitterbuffer_latency_ms);
                info!(
                    "WHEP Input (whepsrc): Set jitterbuffer latency={}ms on existing {}",
                    jitterbuffer_latency_ms, name
                );
            }
            if name.starts_with("webrtcbin") {
                watch_webrtcbin(&element, &cfg.watch, generation);
            }
            // Workaround for GStreamer rtpjitterbuffer packet_spacing bug:
            // After a mute gap (no RTP packets), calculate_packet_spacing sees
            // the large RTP timestamp jump as huge packet spacing. This corrupts
            // lost timer scheduling, causing packets to be held for the duration
            // of the mute gap instead of being output immediately.
            // Setting drop-on-latency on rtpbin propagates to all its
            // jitterbuffers, making them drop queued packets that exceed the
            // configured latency — breaking the stall. Configurable because the
            // workaround costs late packets a downstream WebRTC endpoint could
            // still have used.
            // Upstream: https://gitlab.freedesktop.org/gstreamer/gst-plugins-good/-/merge_requests/951
            if name.starts_with("rtpbin") && element.has_property("drop-on-latency") {
                element.set_property("drop-on-latency", drop_on_latency);
                info!(
                    "WHEP Input (whepsrc): Set drop-on-latency={} on existing {}",
                    drop_on_latency, name
                );
            }
        }

        // Also catch any dynamically added webrtcbins, rtpbins and jitterbuffers
        let watch = Arc::clone(&cfg.watch);
        bin.connect("deep-element-added", false, move |values| {
            let element = values[2].get::<gst::Element>().unwrap();
            let element_name = element.name();

            if element_name.starts_with("webrtcbin") {
                watch_webrtcbin(&element, &watch, generation);
            }

            if element_name.starts_with("webrtcbin") && element.has_property("latency") {
                element.set_property("latency", jitterbuffer_latency_ms);
                info!(
                    "WHEP Input (whepsrc): Set jitterbuffer latency={}ms on {}",
                    jitterbuffer_latency_ms, element_name
                );
            }

            None
        });
    }

    // Set up WHEP diagnostic probes if enabled
    let probe_registry = whep_probe::setup_whep_probes(&whepsrc, &cfg.instance_id);

    let liveadder_weak = cfg.liveadder.clone();
    let video_slots = Arc::clone(&cfg.video_slots);
    let stream_counter = Arc::clone(&cfg.stream_counter);
    let instance_id = cfg.instance_id.clone();

    // whepsrc also creates dynamic src_%u pads like whepclientsrc
    let wrapper_weak = wrapper.downgrade();
    whepsrc.connect_pad_added(move |_src, pad| {
        let pad_name = pad.name();
        let Some(wrapper) = wrapper_weak.upgrade() else {
            return;
        };
        let ghost = match gst::GhostPad::builder_with_target(pad) {
            Ok(builder) => builder.name(pad_name.as_str()).build(),
            Err(e) => {
                error!("WHEP Input: could not ghost pad {}: {}", pad_name, e);
                return;
            }
        };
        if let Err(e) = ghost.set_active(true) {
            error!("WHEP Input: could not activate ghost pad {}: {}", pad_name, e);
            return;
        }
        if let Err(e) = wrapper.add_pad(&ghost) {
            error!("WHEP Input: could not add ghost pad {}: {}", pad_name, e);
            return;
        }
        let src: &gst::Element = wrapper.upcast_ref();
        let pad: &gst::Pad = ghost.upcast_ref();

        info!(
            "WHEP (stable): New pad added on whepsrc: {} - waiting for caps to determine media type",
            pad_name
        );

        if let Some(liveadder) = liveadder_weak.upgrade() {
            let stream_num = stream_counter.fetch_add(1, Ordering::SeqCst);
            if let Err(e) = setup_stream_with_caps_detection(
                src,
                pad,
                &liveadder,
                &video_slots,
                &instance_id,
                stream_num,
                &probe_registry,
            ) {
                error!("Failed to setup stream with caps detection: {}", e);
            }
        } else {
            error!("WHEP (stable): liveadder no longer exists");
        }
    });

    // The ghost pad goes with the pad it exposes, as the pad did before.
    let wrapper_weak = wrapper.downgrade();
    whepsrc.connect_pad_removed(move |_src, pad| {
        if let Some(wrapper) = wrapper_weak.upgrade() {
            if let Some(ghost) = wrapper.static_pad(pad.name().as_str()) {
                let _ = ghost.set_active(false);
                let _ = wrapper.remove_pad(&ghost);
            }
        }
    });

    Ok(whepsrc)
}

/// The block's whepsrc session, rebuilt by the reconnect supervisor.
struct WhepSession {
    config: Arc<SessionConfig>,
    /// The stable bin the block exposes; the session whepsrc lives inside it.
    wrapper: gst::glib::WeakRef<gst::Bin>,
    current: gst::glib::WeakRef<gst::Element>,
    pipeline: Option<gst::glib::WeakRef<gst::Pipeline>>,
    /// The flow has been PLAYING at least once.
    started: bool,
}

impl WhepSession {
    fn pipeline(&mut self) -> Option<gst::Pipeline> {
        if self.pipeline.is_none() {
            let wrapper = self.wrapper.upgrade()?;
            let found = get_pipeline_from_element(wrapper.upcast_ref::<gst::Element>());
            self.pipeline = found.ok().map(|p| p.downgrade());
        }
        self.pipeline.as_ref().and_then(|p| p.upgrade())
    }

    /// Drive the old session to NULL and remove it, and the audio decode
    /// chains it left. Runs on the supervisor thread, never a streaming one.
    fn remove_old(&self, pipeline: &gst::Pipeline, cut: usize) {
        if let Some(old) = self.current.upgrade() {
            // Leaving PLAYING for NULL ends the session; whepsrc deletes the
            // WHEP resource then, best effort.
            if let Err(e) = old.set_state(gst::State::Null) {
                warn!("WHEP Input: old whepsrc did not reach NULL: {}", e);
            }
            if let Some(wrapper) = self.wrapper.upgrade() {
                if let Err(e) = wrapper.remove(&old) {
                    warn!("WHEP Input: could not remove the old whepsrc: {}", e);
                }
                // The old session's ghost pads go; a new session adds its own.
                for ghost in wrapper.src_pads() {
                    if let Err(e) = ghost.set_active(false) {
                        debug!("WHEP Input: could not deactivate an old ghost pad: {}", e);
                    }
                    if let Err(e) = wrapper.remove_pad(&ghost) {
                        debug!("WHEP Input: could not remove an old ghost pad: {}", e);
                    }
                }
            }
        }
        // A stream's audio chain is decodebin_N -> stream_audioconvert_N ->
        // stream_audioresample_N -> a liveadder request pad, behind
        // stream_identity_N. Video streams free their own elements when their
        // pad goes away.
        let id = &self.config.instance_id;
        let liveadder = self.config.liveadder.upgrade();
        for n in 0..cut {
            let probe = format!("{}:decodebin_{}", id, n);
            if pipeline.by_name(&probe).is_none() {
                continue;
            }
            let names = [
                format!("{}:stream_identity_{}", id, n),
                format!("{}:decodebin_{}", id, n),
                format!("{}:stream_audioconvert_{}", id, n),
                format!("{}:stream_audioresample_{}", id, n),
            ];
            let mut elements = Vec::new();
            for name in &names {
                if let Some(element) = pipeline.by_name(name) {
                    elements.push(element);
                }
            }
            let resample_src = pipeline
                .by_name(&names[3])
                .and_then(|e| e.static_pad("src"));
            let mixer_pad = resample_src.and_then(|pad| pad.peer());
            for element in &elements {
                if let Err(e) = element.set_state(gst::State::Null) {
                    debug!(
                        "WHEP Input: old audio chain element did not reach NULL: {}",
                        e
                    );
                }
                if let Err(e) = pipeline.remove(element) {
                    debug!(
                        "WHEP Input: could not remove an old audio chain element: {}",
                        e
                    );
                }
            }
            if let (Some(liveadder), Some(pad)) = (&liveadder, mixer_pad) {
                liveadder.release_request_pad(&pad);
            }
        }
    }
}

impl Session for WhepSession {
    fn flow_state(&mut self) -> FlowState {
        let Some(pipeline) = self.pipeline() else {
            // Not in a pipeline yet is not started; a pipeline that has gone, or
            // an element that has, means the flow is gone.
            let not_yet = self.pipeline.is_none() && self.wrapper.upgrade().is_some();
            return if not_yet {
                FlowState::NotStarted
            } else {
                FlowState::Gone
            };
        };
        let state = pipeline.current_state();
        if state == gst::State::Playing {
            self.started = true;
            return FlowState::Running;
        }
        // A pipeline whose sinks wait for data (the default for live sinks,
        // `async=true`) can sit in a state change toward PLAYING until media
        // arrives, and a first session that never connects sends none. The flow
        // was started all the same, so the attempt timer must run: the pending
        // state says so, current_state() alone does not.
        let (_, _, pending) = pipeline.state(gst::ClockTime::ZERO);
        let starting = pending >= gst::State::Paused && pending > state;
        if starting {
            self.started = true;
            FlowState::Running
        } else if self.started && state < gst::State::Paused {
            FlowState::Gone
        } else {
            FlowState::NotStarted
        }
    }

    fn endpoint_answers(&mut self) -> bool {
        super::reconnect::endpoint_answers(&self.config.whep_endpoint)
    }

    fn rebuild(&mut self, generation: u64) -> Result<(), String> {
        let pipeline = self.pipeline().ok_or("the flow's pipeline is gone")?;
        let cut = self.config.stream_counter.load(Ordering::SeqCst);
        self.remove_old(&pipeline, cut);
        if self.current.upgrade().is_some() {
            warn!(
                "WHEP Input: the old whepsrc is still referenced after removal ({})",
                self.config.instance_id
            );
        }

        let wrapper = self
            .wrapper
            .upgrade()
            .ok_or("the block's whepsrc bin is gone")?;
        let whepsrc =
            make_session(&self.config, generation, &wrapper).map_err(|e| e.to_string())?;
        wrapper
            .add(&whepsrc)
            .map_err(|e| format!("could not add the new whepsrc: {}", e))?;
        self.current = whepsrc.downgrade();
        if let Err(e) = whepsrc.sync_state_with_parent() {
            let _ = whepsrc.set_state(gst::State::Null);
            let _ = wrapper.remove(&whepsrc);
            return Err(format!("the new whepsrc did not start: {}", e));
        }
        Ok(())
    }
}
