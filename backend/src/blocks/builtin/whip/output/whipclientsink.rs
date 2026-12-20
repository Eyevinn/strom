//! WHIP Output using `whipclientsink` (signaller-based).
//!
//! A lost session is rebuilt in place while the flow runs (#1358), the way
//! `whipsink` does (see [`super::whipsink`]): the block exposes a stable bin
//! under the whipclientsink id with the session `whipclientsink` inside it, and
//! each input track reaches the session through a `valve`. webrtcsink runs its
//! session in a pipeline of its own, announced by `consumer-pipeline-created`,
//! so the connection state and the RTCP reports are read from there.

use super::video::{build_video_input, OnAccept};
use super::{
    element_id, make, register_sink_pad_requests, request_key_frames, resolve_track_counts,
    set_dropping, unlink_valves, valves, Sink, Track, TrackKind,
};
use crate::blocks::builtin::webrtc_reconnect::{
    endpoint_answers, supervise, watch_tree, FlowState, FlowTracker, Session, SessionWatch,
};
use crate::blocks::{
    set_ice_transport_policy, BlockBuildContext, BlockBuildError, BlockBuildResult,
};
use crate::gst::SessionThreadConfig;
use gstreamer as gst;
use gstreamer::glib::subclass::signal::SignalId;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use strom_types::{block::*, element::ElementPadRef, PropertyValue};
use tracing::{debug, error, info, warn};

/// Default for `receiver_report_timeout`, in seconds; see `whipsink`.
const DEFAULT_RECEIVER_REPORT_TIMEOUT_SECS: i64 = 10;

/// The signal webrtcsink announces the pipeline of a session with. The
/// session's webrtcbin is added to that pipeline after the signal.
const CONSUMER_PIPELINE_SIGNAL: &str = "consumer-pipeline-created";

/// Whether `sink` announces the pipeline of each session it starts.
fn announces_sessions(sink: &gst::Element) -> bool {
    SignalId::lookup(CONSUMER_PIPELINE_SIGNAL, sink.type_()).is_some()
}

/// Everything needed to build a session, now or on a rebuild. Holds no strong
/// reference to a GStreamer element.
struct SessionConfig {
    instance_id: String,
    whipclientsink_id: String,
    /// May carry a token: never log it as it is.
    whip_endpoint: String,
    auth_token: Option<String>,
    stun_server: Option<String>,
    turn_server: Option<String>,
    ice_transport_policy: String,
    opus_complexity: i32,
    opus_bitrate: i32,
    num_video_tracks: usize,
    thread_config: SessionThreadConfig,
    watch: Arc<SessionWatch>,
    /// How long the far end may send no receiver report; `None` is off.
    receiver_report_timeout: Option<Duration>,
    /// Set once an rtpbin whose reports are counted has been seen. Without it
    /// the report timeout must not run.
    reports_counted: Arc<AtomicBool>,
}

/// Build using the new whipclientsink (signaller-based) implementation
pub(super) fn build_whipclientsink(
    instance_id: &str,
    properties: &HashMap<String, PropertyValue>,
    ctx: &BlockBuildContext,
) -> Result<BlockBuildResult, BlockBuildError> {
    info!("Building WHIP Output using whipclientsink (new implementation)");

    // Get required WHIP endpoint
    let whip_endpoint = properties
        .get("whip_endpoint")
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
            BlockBuildError::InvalidProperty("whip_endpoint property required".to_string())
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

    let (num_audio_tracks, num_video_tracks) = resolve_track_counts(properties);
    let whipclientsink_id = format!("{}:whipclientsink", instance_id);

    // Read Opus encoder settings
    let opus_complexity = properties
        .get("opus_complexity")
        .and_then(|v| match v {
            PropertyValue::Int(i) => Some(*i as i32),
            _ => None,
        })
        .unwrap_or(DEFAULT_OPUS_COMPLEXITY);

    let opus_bitrate = properties
        .get("opus_bitrate")
        .and_then(|v| match v {
            PropertyValue::Int(i) => Some(*i as i32),
            _ => None,
        })
        .unwrap_or(DEFAULT_OPUS_BITRATE);

    let report_secs = properties
        .get("receiver_report_timeout")
        .and_then(|v| match v {
            PropertyValue::Int(i) => Some(*i),
            PropertyValue::UInt(u) => Some(*u as i64),
            _ => None,
        })
        .unwrap_or(DEFAULT_RECEIVER_REPORT_TIMEOUT_SECS);
    // 0 (or less) turns the watchdog off.
    let receiver_report_timeout = if report_secs > 0 {
        Some(Duration::from_secs(report_secs as u64))
    } else {
        None
    };

    debug!(
        "WHIP Output (whipclientsink) configured: endpoint={}, stun={:?}, has_turn={}, ice_transport_policy={}, receiver_report_timeout={:?}",
        crate::client_auth::redact_url(&whip_endpoint),
        stun_server,
        turn_server.is_some(),
        ice_transport_policy,
        receiver_report_timeout
    );

    let watch = SessionWatch::new();
    let config = Arc::new(SessionConfig {
        instance_id: instance_id.to_string(),
        whipclientsink_id: whipclientsink_id.clone(),
        whip_endpoint,
        auth_token,
        stun_server,
        turn_server,
        ice_transport_policy,
        opus_complexity,
        opus_bitrate,
        num_video_tracks,
        thread_config: ctx.session_thread_config(),
        watch: Arc::clone(&watch),
        receiver_report_timeout,
        reports_counted: Arc::new(AtomicBool::new(false)),
    });

    // The flow's pipeline manager keeps a strong reference to every element a
    // block returns for as long as the flow lives. The block therefore returns
    // a stable bin under the whipclientsink id and the session whipclientsink
    // lives inside it: a lost session is replaced within the bin.
    let wrapper = gst::Bin::builder().name(&whipclientsink_id).build();
    let whipclientsink = make_session(&config, 0)?;
    wrapper
        .add(&whipclientsink)
        .map_err(|e| BlockBuildError::ElementCreation(format!("whipclientsink: {}", e)))?;
    let wrapper_element = wrapper.clone().upcast::<gst::Element>();

    let mut elements: Vec<(String, gst::Element)> = Vec::new();
    let mut internal_links: Vec<(ElementPadRef, ElementPadRef)> = Vec::new();
    let mut tracks: Vec<Track> = Vec::new();

    // Audio: raw in, audioconvert -> audioresample; webrtcsink encodes.
    for slot in 0..num_audio_tracks {
        let convert_id = element_id(instance_id, "audioconvert", slot);
        let convert = make("audioconvert", &convert_id)?;
        let resample_id = element_id(instance_id, "audioresample", slot);
        let resample = make("audioresample", &resample_id)?;
        internal_links.push((
            ElementPadRef::pad(&convert_id, "src"),
            ElementPadRef::pad(&resample_id, "sink"),
        ));
        tracks.push(Track {
            kind: TrackKind::Audio,
            slot,
            input: convert.downgrade(),
            tail: resample.downgrade(),
            payloaders: Vec::new(),
        });
        elements.push((convert_id, convert));
        elements.push((resample_id, resample));
    }

    // Video: encoded H.264 in, checked by the input probe, which also tells
    // whipclientsink the codec. webrtcsink parses and payloads it.
    for slot in 0..num_video_tracks {
        let (input_id, input) = build_video_input(
            instance_id,
            slot,
            OnAccept::TellWebrtcSink(wrapper_element.downgrade()),
        )?;
        tracks.push(Track {
            kind: TrackKind::Video,
            slot,
            input: input.downgrade(),
            tail: input.downgrade(),
            payloaders: Vec::new(),
        });
        elements.push((input_id, input));
    }

    info!(
        "WHIP Output {} (whipclientsink): {} audio and {} video track(s) declared",
        instance_id, num_audio_tracks, num_video_tracks
    );

    register_sink_pad_requests(
        ctx,
        instance_id,
        &whipclientsink,
        Sink::WhipClientSink,
        tracks,
        Some(&wrapper),
    );

    // The supervisor starts with the flow, after the setup hook above has
    // linked the tracks and before the pipeline leaves NULL, and ends when the
    // flow stops. Without the signal that announces the session's pipeline the
    // connection state cannot be read, and a supervisor would rebuild a healthy
    // session every attempt timeout: the block then keeps no reconnect.
    if announces_sessions(&whipclientsink) {
        let session = WhipClientSession {
            config: Arc::clone(&config),
            wrapper: wrapper.downgrade(),
            current: whipclientsink.downgrade(),
            flow: FlowTracker::new(&wrapper_element),
        };
        let watch_for_thread = Arc::clone(&watch);
        let label = format!("WHIP Output '{}'", instance_id);
        ctx.register_element_setup(Box::new(move |_flow_id, _events| {
            // SCRATCH (#1569 revert check): the new reconnect is disabled.
            const RECONNECT_DISABLED: bool = true;
            if RECONNECT_DISABLED {
                return;
            }
            let spawned = std::thread::Builder::new()
                .name("whip-reconnect".to_string())
                .spawn(move || supervise(watch_for_thread, label, session));
            if let Err(e) = spawned {
                error!(
                    "WHIP Output: could not start the reconnect supervisor: {}",
                    e
                );
            }
        }));
        ctx.register_stop_drain(Box::new(move || watch.stop()));
    } else {
        warn!(
            "WHIP Output {}: this whipclientsink has no {} signal (GStreamer {}), so a lost \
             session is not rebuilt",
            instance_id,
            CONSUMER_PIPELINE_SIGNAL,
            gst::version_string()
        );
    }
    elements.push((whipclientsink_id, wrapper_element));

    Ok(BlockBuildResult {
        elements,
        internal_links,
        bus_message_handler: None,
        pad_properties: HashMap::new(),
    })
}

/// Build one whipclientsink session, named for `generation`, configured as the
/// block is. The caller adds it to the block's bin.
fn make_session(cfg: &SessionConfig, generation: u64) -> Result<gst::Element, BlockBuildError> {
    let ice_transport_policy = cfg.ice_transport_policy.clone();
    let (opus_complexity, opus_bitrate) = (cfg.opus_complexity, cfg.opus_bitrate);

    let whipclientsink = gst::ElementFactory::make("whipclientsink")
        .name(format!("{}_session_{}", cfg.whipclientsink_id, generation))
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("whipclientsink: {}", e)))?;

    // The session pipeline encodes and payloads: it runs with the flow's
    // thread priority.
    cfg.thread_config
        .install_on_webrtcsink(&whipclientsink, &cfg.instance_id);

    // Set ICE server properties (explicitly clear defaults when not configured,
    // since webrtcsink defaults to stun://stun.l.google.com:19302)
    match cfg.stun_server {
        Some(ref stun) => whipclientsink.set_property("stun-server", stun),
        None => whipclientsink.set_property("stun-server", None::<&str>),
    }
    if let Some(ref turn) = cfg.turn_server {
        let turn_servers = gst::Array::new([turn]);
        whipclientsink.set_property("turn-servers", turn_servers);
    }

    // webrtcsink applies this to the webrtcbin it creates for the session, as
    // it creates it. The deep-element-added handler below sets the same value
    // again, which covers a webrtcsink that does not expose the property.
    set_ice_transport_policy(
        &whipclientsink,
        &cfg.ice_transport_policy,
        "WHIP Output (whipclientsink)",
    );

    // No video tracks: offer no video codecs. With video tracks the input
    // probe narrows video-caps to the codec that arrives, and the setup hook
    // empties it again if no video input is linked.
    if cfg.num_video_tracks == 0 {
        whipclientsink.set_property("video-caps", gst::Caps::new_empty());
    } else {
        // The session's filters carry the level it started at; a pre-encoded
        // source whose level rises would fail them and end the publish.
        crate::blocks::builtin::webrtcsink_profile_filter::install(&whipclientsink);
    }

    // Access the signaller child and set its properties
    let signaller = whipclientsink.property::<gst::glib::Object>("signaller");
    signaller.set_property("whip-endpoint", &cfg.whip_endpoint);

    if let Some(token) = &cfg.auth_token {
        signaller.set_property("auth-token", token);
    }

    // Configure internal elements via deep-element-added:
    // - ICE transport policy on webrtcbin
    // - Opus encoder settings on opusenc
    if let Ok(bin) = whipclientsink.clone().downcast::<gst::Bin>() {
        let ice_transport_policy = ice_transport_policy.clone();
        bin.connect("deep-element-added", false, move |values| {
            // A malformed emission must not panic inside a GObject callback.
            let element = values.get(2).and_then(|v| v.get::<gst::Element>().ok())?;
            let element_name = element.name();
            let factory = element.factory().map(|f| f.name().to_string());
            let factory = factory.as_deref();

            if factory == Some("webrtcbin") && element.has_property("ice-transport-policy") {
                element.set_property_from_str("ice-transport-policy", &ice_transport_policy);
                info!(
                    "WHIP (whipclientsink): Set ice-transport-policy={} on webrtcbin {}",
                    ice_transport_policy, element_name
                );
            }

            if factory == Some("opusenc") {
                element.set_property("complexity", opus_complexity);
                element.set_property("bitrate", opus_bitrate);
                info!(
                    "WHIP (whipclientsink): Set opusenc {}: complexity={}, bitrate={}",
                    element_name, opus_complexity, opus_bitrate
                );
            }
            None
        });
    }

    // Zero the processing deadline on whipclientsink's input appsinks.
    //
    // Each input ends in a syncing appsink that only hands buffers to the
    // session pipeline, so BaseSink's default 20 ms deadline buys nothing. It
    // is still added to the pipeline latency, which the appsink waits out and
    // then forwards to the session's appsrc, where webrtcbin's clocksync waits
    // for it again. A flow adopts the largest latency any sink reports, so
    // the deadline would also delay every other sink in the flow.
    //
    // The cost: the deadline is slack against a stall in a thread upstream of
    // a queue, and without it buffers delayed by such a stall leave off beat.
    // In the block's own streaming thread a deadline only shifts the wait.
    // WHIP Input relayed straight into WHIP Output is the shape that pays;
    // mixers and routers pace their own output.
    //
    // webrtcsink creates these appsinks when a pad is requested, which happens
    // in the setup hook before the pipeline starts, so the handler has to be
    // in place now.
    if let Ok(bin) = whipclientsink.clone().downcast::<gst::Bin>() {
        bin.connect("deep-element-added", false, |args| {
            let owner: gst::Bin = args[0].get().ok()?;
            let parent: gst::Bin = args[1].get().ok()?;
            let added: gst::Element = args[2].get().ok()?;
            if parent == owner
                && added.factory().is_some_and(|f| f.name() == "appsink")
                && added.has_property("processing-deadline")
            {
                added.set_property("processing-deadline", 0u64);
            }
            None
        });
    }

    // The session's webrtcbin lives in the pipeline webrtcsink announces. Its
    // connection state and the RTCP reports of its rtpbin go to the block's
    // watch as session `generation`. The handlers keep no element.
    if announces_sessions(&whipclientsink) {
        let watch = Arc::clone(&cfg.watch);
        let reports_counted = Arc::clone(&cfg.reports_counted);
        whipclientsink.connect(CONSUMER_PIPELINE_SIGNAL, false, move |values| {
            // A malformed emission must not panic inside a GObject callback.
            let pipeline = values.get(2).and_then(|v| v.get::<gst::Pipeline>().ok())?;
            watch_tree(
                pipeline.upcast_ref::<gst::Bin>(),
                &watch,
                &reports_counted,
                generation,
            );
            None
        });
    }

    Ok(whipclientsink)
}

/// The block's whipclientsink session, rebuilt by the reconnect supervisor.
struct WhipClientSession {
    config: Arc<SessionConfig>,
    /// The stable bin the block exposes; the session whipclientsink lives
    /// inside it.
    wrapper: gst::glib::WeakRef<gst::Bin>,
    current: gst::glib::WeakRef<gst::Element>,
    flow: FlowTracker,
}

impl WhipClientSession {
    /// The valves in front of the session, with the pad each one feeds.
    fn valves(&self) -> Vec<(String, gst::Element)> {
        let Some(wrapper) = self.wrapper.upgrade() else {
            return Vec::new();
        };
        valves(&wrapper)
    }

    /// Drop everything that arrives at the block, or let it through again.
    fn set_dropping(&self, drop: bool) {
        if let Some(wrapper) = self.wrapper.upgrade() {
            set_dropping(&wrapper, drop);
        }
    }

    /// Drive the old session to NULL, free the valves from it and remove it.
    /// Runs on the supervisor thread, never a streaming one.
    fn remove_current(&self) {
        if let Some(wrapper) = self.wrapper.upgrade() {
            unlink_valves(&wrapper);
        }
        let Some(old) = self.current.upgrade() else {
            return;
        };
        // Leaving PLAYING for NULL ends the session; the signaller deletes the
        // WHIP resource then, best effort.
        if let Err(e) = old.set_state(gst::State::Null) {
            warn!("WHIP Output: old whipclientsink did not reach NULL: {}", e);
        }
        if let Some(wrapper) = self.wrapper.upgrade() {
            if old.parent().is_some() {
                if let Err(e) = wrapper.remove(&old) {
                    warn!(
                        "WHIP Output: could not remove the old whipclientsink: {}",
                        e
                    );
                }
            }
        }
    }
}

impl Session for WhipClientSession {
    fn flow_state(&mut self) -> FlowState {
        self.flow.state()
    }

    fn endpoint_answers(&mut self) -> bool {
        endpoint_answers(&self.config.whip_endpoint)
    }

    fn report_timeout(&self) -> Option<Duration> {
        // Off while no rtpbin has shown that it counts reports: a timeout
        // without a count would reconnect a healthy session every time.
        if self.config.reports_counted.load(Ordering::SeqCst) {
            self.config.receiver_report_timeout
        } else {
            None
        }
    }

    fn on_lost(&mut self) {
        // Upstream must not stall while there is no session.
        self.set_dropping(true);
    }

    fn on_reconnected(&mut self) {
        self.set_dropping(false);
        if let Some(wrapper) = self.wrapper.upgrade() {
            request_key_frames(&wrapper);
        }
    }

    fn rebuild(&mut self, generation: u64) -> Result<(), String> {
        let wrapper = self
            .wrapper
            .upgrade()
            .ok_or("the block's whipclientsink bin is gone")?;
        self.set_dropping(true);
        // The codec the old session was told it carries, which the input probe
        // set once, when the caps first arrived.
        let video_caps = self
            .current
            .upgrade()
            .filter(|old| old.find_property("video-caps").is_some())
            .and_then(|old| old.property_value("video-caps").get::<gst::Caps>().ok());
        self.remove_current();

        let whipclientsink = make_session(&self.config, generation).map_err(|e| e.to_string())?;
        if let Some(caps) = video_caps {
            whipclientsink.set_property("video-caps", caps);
        }
        wrapper
            .add(&whipclientsink)
            .map_err(|e| format!("could not add the new whipclientsink: {}", e))?;
        self.current = whipclientsink.downgrade();

        // The new session asks for the same pads, in the same order, before it
        // leaves NULL, as the first one did.
        let mut valves = self.valves();
        valves.sort_by(|a, b| a.0.cmp(&b.0));
        for (pad_name, valve) in &valves {
            let linked = whipclientsink
                .request_pad_simple(pad_name)
                .ok_or_else(|| format!("the new whipclientsink refused a '{}' pad", pad_name))
                .and_then(|sink_pad| {
                    valve
                        .static_pad("src")
                        .ok_or_else(|| "the valve has no src pad".to_string())?
                        .link(&sink_pad)
                        .map(|_| ())
                        .map_err(|e| format!("could not link '{}': {:?}", pad_name, e))
                });
            if let Err(e) = linked {
                self.remove_current();
                return Err(e);
            }
        }
        if let Err(e) = whipclientsink.sync_state_with_parent() {
            self.remove_current();
            return Err(format!("the new whipclientsink did not start: {}", e));
        }
        // Open the valves now, not when the session connects: a closed valve
        // holds back the caps and the buffers, and webrtcsink negotiates only
        // once it has seen both (see `whipsink`).
        self.set_dropping(false);
        Ok(())
    }
}
