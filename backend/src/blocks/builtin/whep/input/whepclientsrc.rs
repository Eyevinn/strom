//! WHEP Input using `whepclientsrc` (signaller-based).
//!
//! A lost session is rebuilt in place while the flow runs (#1358), the way
//! `whepsrc` does (see [`super::whepsrc`]): the block exposes a stable bin
//! under the whepclientsrc id with the session `whepclientsrc` inside it, and
//! a lost session is replaced within the bin by a new element. The session
//! bins webrtcsrc builds inside each `whepclientsrc` are driven to NULL by the
//! orphan guard installed on every one (`crate::gst::orphan_guard`, #953).

use crate::blocks::builtin::webrtc_reconnect::{
    endpoint_answers, supervise, watch_tree, FlowState, FlowTracker, Session, SessionWatch,
};
use crate::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult};
use crate::gst::orphan_guard;
use crate::gst::whep_probe;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use strom_types::{block::*, element::ElementPadRef, PropertyValue};
use tracing::{debug, error, info, warn};

use super::stream::{
    get_pipeline_from_element, remove_audio_chains, setup_stream_with_caps_detection,
};
use super::video::{build_video_slots, VideoSlots};
use crate::blocks::builtin::webrtc_props::parse_drop_on_latency;

/// What a whepclientsrc session is built from; kept so a lost session can be
/// built again. Holds no strong reference to a GStreamer element.
struct SessionConfig {
    instance_id: String,
    whepclientsrc_id: String,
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

/// Build using the new whepclientsrc (signaller-based) implementation
pub(super) fn build_whepclientsrc(
    instance_id: &str,
    properties: &HashMap<String, PropertyValue>,
    ctx: &BlockBuildContext,
) -> Result<BlockBuildResult, BlockBuildError> {
    info!("Building WHEP Input using whepclientsrc (new implementation)");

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
    let whepclientsrc_id = format!("{}:whepclientsrc", instance_id);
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

    // Set min-upstream-latency so liveadder accounts for jitterbuffer buffering delay
    if liveadder.find_property("min-upstream-latency").is_some() {
        let min_upstream_ns = jitterbuffer_latency_ms as u64 * 1_000_000;
        liveadder.set_property(
            "min-upstream-latency",
            min_upstream_ns * gst::ClockTime::NSECOND,
        );
        info!(
            "WHEP Input (whepclientsrc): Set min-upstream-latency={}ms on liveadder",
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

    // Create output audio processing chain (after liveadder -> capsfilter)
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
    ctx.register_session_watch(instance_id, Arc::clone(&watch));
    let config = Arc::new(SessionConfig {
        instance_id: instance_id_owned,
        whepclientsrc_id: whepclientsrc_id.clone(),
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
    // a stable bin under the whepclientsrc id and the session whepclientsrc
    // lives inside it: a lost session is replaced within the bin.
    //
    // `async-handling` keeps a session's own asynchronous state change (a
    // webrtcsrc builds session bins and elements while it connects) inside the
    // wrapper. Without it the wrapper posts ASYNC_START to the flow pipeline
    // when a replacement session is added while PLAYING, and the pipeline
    // drops to PAUSED, which stalls every other block in the flow.
    let wrapper = gst::Bin::builder()
        .name(&whepclientsrc_id)
        .property("async-handling", true)
        .build();
    let whepclientsrc = make_session(&config, 0, &wrapper)?;
    wrapper
        .add(&whepclientsrc)
        .map_err(|e| BlockBuildError::ElementCreation(format!("whepclientsrc: {}", e)))?;

    // A lost session is rebuilt in place while the flow runs (#1358). The
    // supervisor starts with the flow, after the block is linked and before
    // the pipeline leaves NULL, and ends when the flow stops.
    let session = WhepClientSession {
        config: Arc::clone(&config),
        wrapper: wrapper.downgrade(),
        current: whepclientsrc.downgrade(),
        flow: FlowTracker::new(wrapper.upcast_ref::<gst::Element>()),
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
        "WHEP Input (whepclientsrc) configured: endpoint={}, stun={:?}, has_turn={}, ice_transport_policy={}",
        crate::redact::origin(&config.whep_endpoint),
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
        (whepclientsrc_id, wrapper.upcast::<gst::Element>()),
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

/// Build one whepclientsrc, configured and wired to the block's output chain
/// through its `pad-added` handler. `generation` is the session number the
/// state watchers report as. Each pad the whepclientsrc adds is ghosted on
/// `wrapper`, the stable bin the block exposes, and the stream is set up on the
/// ghost pad. The caller adds the returned element to `wrapper`.
fn make_session(
    cfg: &SessionConfig,
    generation: u64,
    wrapper: &gst::Bin,
) -> Result<gst::Element, BlockBuildError> {
    let jitterbuffer_latency_ms = cfg.jitterbuffer_latency_ms;
    let drop_on_latency = cfg.drop_on_latency;

    let whepclientsrc = gst::ElementFactory::make("whepclientsrc")
        .name(format!("{}_session_{}", cfg.whepclientsrc_id, generation))
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("whepclientsrc: {}", e)))?;

    // Set ICE server properties on the source (explicitly clear defaults when
    // not configured, since webrtcsrc defaults to stun://stun.l.google.com:19302)
    match cfg.stun_server {
        Some(ref stun) => whepclientsrc.set_property("stun-server", stun),
        None => whepclientsrc.set_property("stun-server", None::<&str>),
    }
    if let Some(ref turn) = cfg.turn_server {
        // webrtcsrc has no singular `turn-server` property (that is webrtcbin's
        // and whepsrc's); setting it panics at build. It takes a list.
        let turn_servers = gst::Array::new([turn]);
        whepclientsrc.set_property("turn-servers", turn_servers);
    }

    // Access the signaller child and set its properties
    let signaller = whepclientsrc.property::<gst::glib::Object>("signaller");
    signaller.set_property("whep-endpoint", &cfg.whep_endpoint);

    if let Some(token) = &cfg.auth_token {
        signaller.set_property("auth-token", token);
    }

    // Set up WHEP diagnostic probes if enabled
    let probe_registry = whep_probe::setup_whep_probes(&whepclientsrc, &cfg.instance_id);

    let liveadder_weak = cfg.liveadder.clone();
    let video_slots = Arc::clone(&cfg.video_slots);
    let stream_counter = Arc::clone(&cfg.stream_counter);
    let instance_id = cfg.instance_id.clone();

    // Set up pad-added callback on whepclientsrc
    // This handles dynamic pads created when WebRTC streams are negotiated
    // NOTE: We can't trust pad names OR query_caps at pad-added time.
    // The actual caps are only set after negotiation completes.
    // Strategy: Ghost the pad on the block's bin, install a pad probe to detect
    // actual caps, then:
    // - Audio: decode and route to liveadder
    // - Video: decode into its slot's tee if that output is linked, otherwise
    //   discard via fakesink (no decode - that would be expensive)
    let wrapper_weak = wrapper.downgrade();
    whepclientsrc.connect_pad_added(move |_src, pad| {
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
            error!(
                "WHEP Input: could not activate ghost pad {}: {}",
                pad_name, e
            );
            return;
        }
        let src: &gst::Element = wrapper.upcast_ref();
        let pad: &gst::Pad = ghost.upcast_ref();

        info!(
            "WHEP: New pad added on whepclientsrc: {} - waiting for caps to determine media type",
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
            error!("WHEP: liveadder no longer exists");
        }

        // Added to the bin only now, linked (#1990). `add_pad` emits
        // `pad-added` on the bin, a flow element, and the flow gives an
        // unlinked dynamic pad an auto-tee, which would take the stream.
        if let Err(e) = wrapper.add_pad(&ghost) {
            error!("WHEP Input: could not add ghost pad {}: {}", pad_name, e);
        }
    });

    // The ghost pad goes with the pad it exposes.
    let wrapper_weak = wrapper.downgrade();
    whepclientsrc.connect_pad_removed(move |_src, pad| {
        if let Some(wrapper) = wrapper_weak.upgrade() {
            if let Some(ghost) = wrapper.static_pad(pad.name().as_str()) {
                let _ = ghost.set_active(false);
                let _ = wrapper.remove_pad(&ghost);
            }
        }
    });

    // ALSO hook into the internal webrtcbin to catch pads that don't get ghostpadded
    // whepclientsrc is a GstBin - we need to find the webrtcbin inside and listen to its pad-added
    if let Ok(bin) = whepclientsrc.clone().downcast::<gst::Bin>() {
        let liveadder_weak2 = cfg.liveadder.clone();
        let whepclientsrc_weak = whepclientsrc.downgrade();
        let ice_transport_policy = cfg.ice_transport_policy.clone();

        // whepclientsrc shares webrtcbasesrc's session teardown with whipserversrc:
        // a task on its own thread takes each session's bin to NULL and removes it,
        // which can land while this pipeline is on its way down and leave the bin
        // orphaned above NULL. Scoped to session bins, and the NULL transition runs
        // off the calling thread (see `crate::gst::orphan_guard`, #953).
        orphan_guard::install_for_webrtc_sessions(&bin);

        // Use deep-element-added to catch webrtcbin when it's created
        bin.connect("deep-element-added", false, move |values| {
                // A malformed emission must not panic inside a GObject callback.
                let element = values.get(2).and_then(|v| v.get::<gst::Element>().ok())?;
                let element_name = element.name();

                // Workaround for GStreamer rtpjitterbuffer packet_spacing bug:
                // see comment in build_whepsrc iterate_recurse for details.
                if element_name.starts_with("rtpbin") && element.has_property("drop-on-latency") {
                    element.set_property("drop-on-latency", drop_on_latency);
                    info!(
                        "WHEP Input (whepclientsrc): Set drop-on-latency={} on {}",
                        drop_on_latency, element_name
                    );
                }

                // Look for webrtcbin
                if element_name.starts_with("webrtcbin") {
                    info!("WHEP: Found webrtcbin: {}", element_name);

                    // Set jitterbuffer latency on webrtcbin
                    if element.has_property("latency") {
                        element.set_property("latency", jitterbuffer_latency_ms);
                        info!(
                            "WHEP Input (whepclientsrc): Set jitterbuffer latency={}ms on {}",
                            jitterbuffer_latency_ms, element_name
                        );
                    }

                    // Set ICE transport policy on webrtcbin (from config)
                    if element.has_property("ice-transport-policy") {
                        element.set_property_from_str("ice-transport-policy", &ice_transport_policy);
                        info!(
                            "WHEP Input: Set ice-transport-policy={} on webrtcbin {}",
                            ice_transport_policy, element_name
                        );
                    }

                    let liveadder_weak3 = liveadder_weak2.clone();
                    let whepclientsrc_weak2 = whepclientsrc_weak.clone();

                    // Connect to webrtcbin's pad-added signal
                    element.connect_pad_added(move |_webrtcbin, pad| {
                        let pad_name = pad.name();

                        // Only handle src pads
                        if pad.direction() != gst::PadDirection::Src {
                            return;
                        }

                        info!(
                            "WHEP: webrtcbin pad-added: {} (direction: {:?})",
                            pad_name,
                            pad.direction()
                        );

                        // Check if this pad is already linked (ghostpadded)
                        if pad.is_linked() {
                            info!(
                                "WHEP: webrtcbin pad {} is already linked, skipping",
                                pad_name
                            );
                            return;
                        }

                        // This pad is NOT linked - we need to handle it ourselves
                        info!(
                            "WHEP: webrtcbin pad {} is NOT linked - handling directly",
                            pad_name
                        );

                        // Get whepclientsrc - we need it to create ghost pads
                        let whepclientsrc = match whepclientsrc_weak2.upgrade() {
                            Some(e) => e,
                            None => {
                                error!("WHEP: whepclientsrc no longer exists");
                                return;
                            }
                        };

                        // We don't need the pipeline here anymore since the whepclientsrc pad-added
                        // callback will handle the stream setup, but keep the check to detect errors early
                        let _pipeline = match get_pipeline_from_element(&whepclientsrc) {
                            Ok(p) => p,
                            Err(e) => {
                                error!("WHEP: Failed to get pipeline: {}", e);
                                return;
                            }
                        };

                        if let Some(_liveadder) = liveadder_weak3.upgrade() {
                            // Don't increment stream counter here - the whepclientsrc pad-added callback will do it
                            info!(
                                "WHEP: Setting up unlinked webrtcbin pad {}",
                                pad_name
                            );

                            // We need to ghostpad through the bin hierarchy:
                            // webrtcbin (pad) -> whep-client bin (ghost) -> whepclientsrc (ghost)

                            // Step 1: Find the whep-client bin (parent of webrtcbin)
                            let webrtcbin = match pad.parent_element() {
                                Some(e) => e,
                                None => {
                                    error!("WHEP: Could not get parent element of pad {}", pad_name);
                                    return;
                                }
                            };

                            let whep_client_bin = match webrtcbin.parent() {
                                Some(p) => p,
                                None => {
                                    error!("WHEP: Could not get parent of webrtcbin");
                                    return;
                                }
                            };

                            let whep_client_bin = match whep_client_bin.downcast::<gst::Bin>() {
                                Ok(b) => b,
                                Err(_) => {
                                    error!("WHEP: Parent of webrtcbin is not a bin");
                                    return;
                                }
                            };

                            info!("WHEP: Found intermediate bin: {}", whep_client_bin.name());

                            // Step 2: Create ghost pad on whep-client bin to expose webrtcbin pad
                            let intermediate_ghost_name = format!("ghost_intermediate_{}", pad_name);
                            let intermediate_ghost = match gst::GhostPad::builder_with_target(pad) {
                                Ok(builder) => builder.name(&intermediate_ghost_name).build(),
                                Err(e) => {
                                    error!("WHEP: Failed to create intermediate ghost pad: {}", e);
                                    return;
                                }
                            };

                            if let Err(e) = whep_client_bin.add_pad(&intermediate_ghost) {
                                error!("WHEP: Failed to add intermediate ghost pad to whep-client bin: {}", e);
                                return;
                            }

                            if let Err(e) = intermediate_ghost.set_active(true) {
                                error!("WHEP: Failed to activate intermediate ghost pad: {}", e);
                                return;
                            }

                            info!("WHEP: Created intermediate ghost pad {} on whep-client bin", intermediate_ghost_name);

                            // Step 3: Create ghost pad on whepclientsrc to expose the intermediate ghost pad
                            let outer_ghost_name = format!("ghost_audio_{}", pad_name);
                            let outer_ghost = match gst::GhostPad::builder_with_target(&intermediate_ghost) {
                                Ok(builder) => builder.name(&outer_ghost_name).build(),
                                Err(e) => {
                                    error!("WHEP: Failed to create outer ghost pad: {}", e);
                                    return;
                                }
                            };

                            if let Ok(whepclientsrc_bin) = whepclientsrc.clone().downcast::<gst::Bin>() {
                                if let Err(e) = whepclientsrc_bin.add_pad(&outer_ghost) {
                                    error!("WHEP: Failed to add outer ghost pad to whepclientsrc: {}", e);
                                    return;
                                }

                                if let Err(e) = outer_ghost.set_active(true) {
                                    error!("WHEP: Failed to activate outer ghost pad: {}", e);
                                    return;
                                }

                                info!(
                                    "WHEP: Created outer ghost pad {} on whepclientsrc - will be handled by pad-added callback",
                                    outer_ghost_name
                                );
                            } else {
                                error!("WHEP: whepclientsrc is not a bin, cannot add ghost pad");
                            }
                        }
                    });
                }

                None
            });

        // The session's state, for the reconnect supervisor. The handlers
        // keep no element.
        let reports_counted = Arc::new(AtomicBool::new(false));
        watch_tree(&bin, &cfg.watch, &reports_counted, generation);
    }

    Ok(whepclientsrc)
}

/// The block's whepclientsrc session, rebuilt by the reconnect supervisor.
struct WhepClientSession {
    config: Arc<SessionConfig>,
    /// The stable bin the block exposes; the session whepclientsrc lives inside
    /// it.
    wrapper: gst::glib::WeakRef<gst::Bin>,
    current: gst::glib::WeakRef<gst::Element>,
    flow: FlowTracker,
}

impl WhepClientSession {
    /// Drive the old session to NULL and remove it, and the audio decode chains
    /// it left. Runs on the supervisor thread, never a streaming one.
    fn remove_old(&self, pipeline: &gst::Pipeline, cut: usize) {
        if let Some(old) = self.current.upgrade() {
            // Leaving PLAYING for NULL ends the session; the signaller deletes
            // the WHEP resource then, best effort.
            if let Err(e) = old.set_state(gst::State::Null) {
                warn!("WHEP Input: old whepclientsrc did not reach NULL: {}", e);
            }
            if let Some(wrapper) = self.wrapper.upgrade() {
                if let Err(e) = wrapper.remove(&old) {
                    warn!("WHEP Input: could not remove the old whepclientsrc: {}", e);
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
        remove_audio_chains(
            pipeline,
            &self.config.instance_id,
            self.config.liveadder.upgrade().as_ref(),
            cut,
        );
    }
}

impl Session for WhepClientSession {
    fn flow_state(&mut self) -> FlowState {
        self.flow.state()
    }

    fn endpoint_answers(&mut self) -> bool {
        endpoint_answers(&self.config.whep_endpoint)
    }

    fn rebuild(&mut self, generation: u64) -> Result<(), String> {
        let pipeline = self.flow.pipeline().ok_or("the flow's pipeline is gone")?;
        let cut = self.config.stream_counter.load(Ordering::SeqCst);
        self.remove_old(&pipeline, cut);
        if self.current.upgrade().is_some() {
            warn!(
                "WHEP Input: the old whepclientsrc is still referenced after removal ({})",
                self.config.instance_id
            );
        }

        let wrapper = self
            .wrapper
            .upgrade()
            .ok_or("the block's whepclientsrc bin is gone")?;
        let whepclientsrc =
            make_session(&self.config, generation, &wrapper).map_err(|e| e.to_string())?;
        wrapper
            .add(&whepclientsrc)
            .map_err(|e| format!("could not add the new whepclientsrc: {}", e))?;
        self.current = whepclientsrc.downgrade();
        if let Err(e) = whepclientsrc.sync_state_with_parent() {
            let _ = whepclientsrc.set_state(gst::State::Null);
            let _ = wrapper.remove(&whepclientsrc);
            return Err(format!("the new whepclientsrc did not start: {}", e));
        }
        Ok(())
    }
}
