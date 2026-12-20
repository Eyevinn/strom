//! WHIP Output using the legacy `whipsink`.
//!
//! A lost session is rebuilt in place while the flow runs (#1357). The block
//! exposes a stable bin under the whipsink id, with the session `whipsink`
//! inside it, so the manager never holds a replaced session. Each input track
//! reaches the session through a `valve` (see [`register_sink_pad_requests`]):
//! while there is no session the valves drop and upstream keeps flowing.
//!
//! A session counts as lost by the rules of [`crate::blocks::builtin::webrtc_reconnect`]
//! (ICE or connection failed, never connected) and also when the far end sends
//! no RTCP receiver report for `receiver_report_timeout` seconds. The second
//! is the case of a media server that restarts and keeps ICE up: the
//! publisher's `connection-state` stays `connected` and its own counters keep
//! rising, so receiver reports are the only sign. libnice and webrtcbin do not
//! expose consent freshness (RFC 7675) as a property or signal, so it is not
//! used.

use super::video::{build_video_input, CodecChains, OnAccept};
use super::{
    element_id, make, register_sink_pad_requests, resolve_track_counts, Sink, Track, TrackKind,
    VALVE_INFIX,
};
use crate::blocks::builtin::webrtc_reconnect::{
    endpoint_answers, supervise, watch_rtpbin, watch_webrtcbin, FlowState, FlowTracker, Session,
    SessionWatch,
};
use crate::blocks::{
    set_ice_transport_policy, BlockBuildContext, BlockBuildError, BlockBuildResult,
};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use strom_types::{block::*, element::ElementPadRef, PropertyValue};
use tracing::{debug, error, info, warn};

/// Default for `receiver_report_timeout`, in seconds. Receivers send RTCP
/// about every 2.5 to 7.5 s, so this leaves room for a missed report or two.
const DEFAULT_RECEIVER_REPORT_TIMEOUT_SECS: i64 = 10;

/// Everything needed to build a session, now or on a rebuild.
struct SessionConfig {
    instance_id: String,
    whipsink_id: String,
    whip_endpoint: String,
    auth_token: Option<String>,
    stun_server: Option<String>,
    turn_server: Option<String>,
    ice_transport_policy: String,
    watch: Arc<SessionWatch>,
    /// How long the far end may send no receiver report; `None` is off.
    receiver_report_timeout: Option<Duration>,
    /// Set once an rtpbin whose reports are counted has been seen. Without it
    /// the report timeout must not run.
    reports_counted: Arc<AtomicBool>,
}

/// Build using the stable whipsink implementation
pub(super) fn build_whipsink(
    instance_id: &str,
    properties: &HashMap<String, PropertyValue>,
    ctx: &BlockBuildContext,
) -> Result<BlockBuildResult, BlockBuildError> {
    info!("Building WHIP Output using whipsink (stable)");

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

    let stun_server = ctx.stun_server();
    let turn_server = ctx.turn_server();

    let (num_audio_tracks, num_video_tracks) = resolve_track_counts(properties);
    let whipsink_id = format!("{}:whipsink", instance_id);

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

    info!(
        "WHIP Output opusenc: complexity={}, bitrate={}",
        opus_complexity, opus_bitrate
    );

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

    let ice_transport_policy = ctx.resolve_ice_transport_policy(properties);

    debug!(
        "WHIP Output (whipsink legacy) configured: endpoint={}, stun={:?}, has_turn={}, ice_transport_policy={}, receiver_report_timeout={:?}",
        crate::client_auth::redact_url(&whip_endpoint),
        stun_server,
        turn_server.is_some(),
        ice_transport_policy,
        receiver_report_timeout
    );

    let watch = SessionWatch::new();
    let config = Arc::new(SessionConfig {
        instance_id: instance_id.to_string(),
        whipsink_id: whipsink_id.clone(),
        whip_endpoint,
        auth_token,
        stun_server,
        turn_server,
        ice_transport_policy,
        watch: Arc::clone(&watch),
        receiver_report_timeout,
        reports_counted: Arc::new(AtomicBool::new(false)),
    });

    // The flow's pipeline manager keeps a strong reference to every element a
    // block returns for as long as the flow lives. The block therefore returns
    // a stable bin under the whipsink id and the session whipsink lives inside
    // it: a lost session is replaced within the bin and finalized with it.
    let wrapper = gst::Bin::builder().name(&whipsink_id).build();
    let whipsink = make_session(&config, 0)?;
    wrapper
        .add(&whipsink)
        .map_err(|e| BlockBuildError::ElementCreation(format!("whipsink: {}", e)))?;

    let mut elements: Vec<(String, gst::Element)> = Vec::new();
    let mut internal_links: Vec<(ElementPadRef, ElementPadRef)> = Vec::new();
    let mut tracks: Vec<Track> = Vec::new();

    // Audio: raw in, audioconvert -> audioresample -> opusenc -> rtpopuspay.
    for slot in 0..num_audio_tracks {
        let chain = [
            (
                "audioconvert",
                element_id(instance_id, "audioconvert", slot),
            ),
            (
                "audioresample",
                element_id(instance_id, "audioresample", slot),
            ),
            ("opusenc", element_id(instance_id, "opusenc", slot)),
            ("rtpopuspay", element_id(instance_id, "rtpopuspay", slot)),
        ];
        let mut built = Vec::new();
        for (factory, id) in &chain {
            built.push(make(factory, id)?);
        }
        built[2].set_property("complexity", opus_complexity);
        built[2].set_property("bitrate", opus_bitrate);
        for pair in chain.windows(2) {
            internal_links.push((
                ElementPadRef::pad(&pair[0].1, "src"),
                ElementPadRef::pad(&pair[1].1, "sink"),
            ));
        }
        tracks.push(Track {
            kind: TrackKind::Audio,
            slot,
            input: built[0].downgrade(),
            tail: built[3].downgrade(),
            payloaders: vec![built[3].downgrade()],
        });
        elements.extend(chain.into_iter().map(|(_, id)| id).zip(built));
    }

    // Video: encoded in, checked by the input probe, which links it on to the
    // chain for the codec that arrived. Each codec's payloader feeds a funnel,
    // so the track has one tail for the setup hook whatever the codec.
    for slot in 0..num_video_tracks {
        let parse_id = element_id(instance_id, "h264parse", slot);
        let parse = make("h264parse", &parse_id)?;
        let h264_pay_id = element_id(instance_id, "rtph264pay", slot);
        let h264_pay = make("rtph264pay", &h264_pay_id)?;
        // SPS and PPS with every IDR, so the receiver can start decoding at
        // any keyframe it asks for, not only the first.
        h264_pay.set_property("config-interval", -1i32);
        // Send each access unit as soon as it is packetised, without waiting
        // for the next one: the mode webrtcsink uses for WebRTC.
        if h264_pay.find_property("aggregate-mode").is_some() {
            h264_pay.set_property_from_str("aggregate-mode", "zero-latency");
        }
        let vp8_pay_id = element_id(instance_id, "rtpvp8pay", slot);
        let vp8_pay = make("rtpvp8pay", &vp8_pay_id)?;
        let vp9_pay_id = element_id(instance_id, "rtpvp9pay", slot);
        let vp9_pay = make("rtpvp9pay", &vp9_pay_id)?;
        let funnel_id = element_id(instance_id, "video_funnel", slot);
        let funnel = make("funnel", &funnel_id)?;

        let (input_id, input) = build_video_input(
            instance_id,
            slot,
            OnAccept::LinkTo(CodecChains {
                h264: parse.downgrade(),
                vp8: vp8_pay.downgrade(),
                vp9: vp9_pay.downgrade(),
            }),
        )?;
        internal_links.push((
            ElementPadRef::pad(&parse_id, "src"),
            ElementPadRef::pad(&h264_pay_id, "sink"),
        ));
        for pay_id in [&h264_pay_id, &vp8_pay_id, &vp9_pay_id] {
            internal_links.push((
                ElementPadRef::pad(pay_id, "src"),
                ElementPadRef::pad(&funnel_id, "sink_%u"),
            ));
        }
        tracks.push(Track {
            kind: TrackKind::Video,
            slot,
            input: input.downgrade(),
            tail: funnel.downgrade(),
            payloaders: vec![
                h264_pay.downgrade(),
                vp8_pay.downgrade(),
                vp9_pay.downgrade(),
            ],
        });
        elements.push((input_id, input));
        elements.push((parse_id, parse));
        elements.push((h264_pay_id, h264_pay));
        elements.push((vp8_pay_id, vp8_pay));
        elements.push((vp9_pay_id, vp9_pay));
        elements.push((funnel_id, funnel));
    }

    info!(
        "WHIP Output {} (whipsink): {} audio and {} video track(s) declared",
        instance_id, num_audio_tracks, num_video_tracks
    );

    register_sink_pad_requests(
        ctx,
        instance_id,
        &whipsink,
        Sink::WhipSink,
        tracks,
        Some(&wrapper),
    );

    // The supervisor starts with the flow, after the setup hook above has
    // linked the tracks and before the pipeline leaves NULL, and ends when the
    // flow stops.
    let session = WhipSession {
        config: Arc::clone(&config),
        wrapper: wrapper.downgrade(),
        current: whipsink.downgrade(),
        flow: FlowTracker::new(wrapper.upcast_ref::<gst::Element>()),
    };
    let watch_for_thread = Arc::clone(&watch);
    let label = format!("WHIP Output '{}'", instance_id);
    ctx.register_element_setup(Box::new(move |_flow_id, _events| {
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

    elements.push((whipsink_id, wrapper.upcast::<gst::Element>()));

    Ok(BlockBuildResult {
        elements,
        internal_links,
        bus_message_handler: None,
        pad_properties: HashMap::new(),
    })
}

/// Build one whipsink session, named for `generation`, configured as the block
/// is. The caller adds it to the block's bin.
fn make_session(cfg: &SessionConfig, generation: u64) -> Result<gst::Element, BlockBuildError> {
    let whipsink = gst::ElementFactory::make("whipsink")
        .name(format!("{}_session_{}", cfg.whipsink_id, generation))
        .build()
        .map_err(|e| BlockBuildError::ElementCreation(format!("whipsink: {}", e)))?;

    whipsink.set_property("whip-endpoint", &cfg.whip_endpoint);
    // Explicitly clear defaults when not configured,
    // since whipsink defaults to stun://stun.l.google.com:19302
    match cfg.stun_server {
        Some(ref stun) => whipsink.set_property("stun-server", stun),
        None => whipsink.set_property("stun-server", None::<&str>),
    }
    if let Some(ref turn) = cfg.turn_server {
        whipsink.set_property("turn-server", turn);
    }
    if let Some(token) = &cfg.auth_token {
        whipsink.set_property("auth-token", token);
    }

    // whipsink forwards this to the webrtcbin it owns. The handler installed
    // below sets the same value on that webrtcbin, which covers a whipsink that
    // does not expose the property.
    set_ice_transport_policy(
        &whipsink,
        &cfg.ice_transport_policy,
        "WHIP Output (whipsink)",
    );

    setup_incoming_rtp_handler(&whipsink, cfg, generation);
    Ok(whipsink)
}

/// Setup handler for unexpected incoming RTP on WHIP sink elements, and the
/// session watch: webrtcbin's connection state and the RTCP reports on its
/// rtpbin are reported to the block's [`SessionWatch`] as session `generation`.
fn setup_incoming_rtp_handler(whip_element: &gst::Element, cfg: &SessionConfig, generation: u64) {
    let instance_id = cfg.instance_id.as_str();
    let bin = match whip_element.clone().downcast::<gst::Bin>() {
        Ok(b) => b,
        Err(_) => {
            warn!("WHIP: Element is not a bin, cannot setup incoming RTP handler");
            return;
        }
    };

    let ice_transport_policy = cfg.ice_transport_policy.clone();
    let watch = Arc::clone(&cfg.watch);
    let reports_counted = Arc::clone(&cfg.reports_counted);

    // Elements whipsink built before this point, then those it adds later.
    for element in bin.iterate_recurse().into_iter().flatten() {
        watch_element(&element, &watch, &reports_counted, generation);
    }

    bin.connect("deep-element-added", false, move |values| {
        // A malformed emission must not panic inside a GObject callback.
        let (Some(parent_bin), Some(element)) = (
            values.first().and_then(|v| v.get::<gst::Bin>().ok()),
            values.get(2).and_then(|v| v.get::<gst::Element>().ok()),
        ) else {
            return None;
        };
        let element_name = element.name();
        let element_type = element.type_().name();

        watch_element(&element, &watch, &reports_counted, generation);

        if element_name.starts_with("webrtcbin") && element.has_property("ice-transport-policy") {
            element.set_property_from_str("ice-transport-policy", &ice_transport_policy);
            info!(
                "WHIP: Set ice-transport-policy={} on webrtcbin {}",
                ice_transport_policy, element_name
            );
        }

        if element_type == "TransportReceiveBin" {
            info!(
                "WHIP: Found {} (parent bin: {}), checking for unlinked src pads",
                element_name,
                parent_bin.name()
            );

            let element_name_clone = element_name.to_string();

            for pad in element.src_pads() {
                let pad_name = pad.name();
                if !pad.is_linked() && pad_name.contains("rtp_src") {
                    let direct_parent = match element.parent() {
                        Some(p) => match p.downcast::<gst::Bin>() {
                            Ok(bin) => bin,
                            Err(_) => continue,
                        },
                        None => continue,
                    };

                    let fakesink_name = format!("whip_fakesink_{}", pad_name);
                    if let Ok(fakesink) = gst::ElementFactory::make("fakesink")
                        .name(&fakesink_name)
                        .property("sync", false)
                        .property("async", false)
                        .build()
                    {
                        if direct_parent.add(&fakesink).is_err() {
                            continue;
                        }
                        let _ = fakesink.sync_state_with_parent();
                        if let Some(sink_pad) = fakesink.static_pad("sink") {
                            if pad.link(&sink_pad).is_ok() {
                                info!("WHIP: Linked {} to fakesink", pad_name);
                            }
                        }
                    }
                }
            }

            element.connect_pad_added(move |elem, pad| {
                let pad_name = pad.name();
                if pad.direction() != gst::PadDirection::Src {
                    return;
                }

                info!("WHIP: {} pad-added: {}", element_name_clone, pad_name);

                if pad.is_linked() || !pad_name.contains("rtp_src") {
                    return;
                }

                let direct_parent = match elem.parent() {
                    Some(p) => match p.downcast::<gst::Bin>() {
                        Ok(bin) => bin,
                        Err(_) => return,
                    },
                    None => return,
                };

                let fakesink_name = format!("whip_fakesink_{}", pad_name);
                if let Ok(fakesink) = gst::ElementFactory::make("fakesink")
                    .name(&fakesink_name)
                    .property("sync", false)
                    .property("async", false)
                    .build()
                {
                    if direct_parent.add(&fakesink).is_err() {
                        return;
                    }
                    let _ = fakesink.sync_state_with_parent();
                    if let Some(sink_pad) = fakesink.static_pad("sink") {
                        if pad.link(&sink_pad).is_ok() {
                            info!("WHIP: Linked new pad {} to fakesink", pad_name);
                        }
                    }
                }
            });
        }

        None
    });

    info!("WHIP: Incoming RTP handler installed for {}", instance_id);
}

/// Report what `element` can tell about its session to `watch`: the connection
/// state of a webrtcbin and the RTCP reports on an rtpbin.
fn watch_element(
    element: &gst::Element,
    watch: &Arc<SessionWatch>,
    reports_counted: &AtomicBool,
    generation: u64,
) {
    // Match on the factory, not the instance name: whipsink names its webrtcbin
    // "whip-webrtcbin", which a name prefix test misses, so the session never
    // looked connected and was rebuilt after the attempt timeout.
    let factory = element.factory().map(|f| f.name().to_string());
    let factory = factory.as_deref();
    if factory == Some("webrtcbin") {
        watch_webrtcbin(element, watch, generation);
    } else if factory == Some("rtpbin") {
        if watch_rtpbin(element, watch, generation) {
            reports_counted.store(true, Ordering::SeqCst);
        } else {
            warn!(
                "WHIP Output: this rtpbin has no on-ssrc-active signal (GStreamer {}), so a \
                 session that loses its receiver is not detected; ICE failure still is",
                gst::version_string()
            );
        }
    }
}

/// The block's whipsink session, rebuilt by the reconnect supervisor.
struct WhipSession {
    config: Arc<SessionConfig>,
    /// The stable bin the block exposes; the session whipsink lives inside it.
    wrapper: gst::glib::WeakRef<gst::Bin>,
    current: gst::glib::WeakRef<gst::Element>,
    flow: FlowTracker,
}

impl WhipSession {
    /// The valves in front of the session, with the whipsink pad each one feeds.
    fn valves(&self) -> Vec<(String, gst::Element)> {
        let Some(wrapper) = self.wrapper.upgrade() else {
            return Vec::new();
        };
        let prefix = format!("{}{}", wrapper.name(), VALVE_INFIX);
        wrapper
            .children()
            .into_iter()
            .filter_map(|child| {
                let pad = child.name().strip_prefix(prefix.as_str())?.to_string();
                Some((pad, child))
            })
            .collect()
    }

    /// Drop everything that arrives at the block, or let it through again.
    fn set_dropping(&self, drop: bool) {
        for (_, valve) in self.valves() {
            valve.set_property("drop", drop);
        }
    }

    /// Drive the old session to NULL, free the valves from it and remove it.
    /// Runs on the supervisor thread, never a streaming one.
    fn remove_current(&self) {
        for (_, valve) in self.valves() {
            if let Some(src) = valve.static_pad("src") {
                if let Some(peer) = src.peer() {
                    if let Err(e) = src.unlink(&peer) {
                        debug!("WHIP Output: could not unlink an old session pad: {}", e);
                    }
                }
            }
        }
        let Some(old) = self.current.upgrade() else {
            return;
        };
        // Leaving PLAYING for NULL ends the session; whipsink deletes the WHIP
        // resource then, best effort.
        if let Err(e) = old.set_state(gst::State::Null) {
            warn!("WHIP Output: old whipsink did not reach NULL: {}", e);
        }
        if let Some(wrapper) = self.wrapper.upgrade() {
            if old.parent().is_some() {
                if let Err(e) = wrapper.remove(&old) {
                    warn!("WHIP Output: could not remove the old whipsink: {}", e);
                }
            }
        }
    }
}

impl Session for WhipSession {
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
        // The new session starts mid-stream: ask upstream for a key frame with
        // headers so a receiver can decode from the first frame it gets.
        for (_, valve) in self.valves() {
            if let Some(pad) = valve.static_pad("sink") {
                pad.push_event(
                    gst_video::UpstreamForceKeyUnitEvent::builder()
                        .all_headers(true)
                        .build(),
                );
            }
        }
    }

    fn rebuild(&mut self, generation: u64) -> Result<(), String> {
        let wrapper = self
            .wrapper
            .upgrade()
            .ok_or("the block's whipsink bin is gone")?;
        self.set_dropping(true);
        self.remove_current();

        let whipsink = make_session(&self.config, generation).map_err(|e| e.to_string())?;
        wrapper
            .add(&whipsink)
            .map_err(|e| format!("could not add the new whipsink: {}", e))?;
        self.current = whipsink.downgrade();

        // The new session asks for the same pads, in the same order, before it
        // leaves NULL, as the first one did.
        let mut valves = self.valves();
        valves.sort_by(|a, b| a.0.cmp(&b.0));
        for (pad_name, valve) in &valves {
            let linked = whipsink
                .request_pad_simple(pad_name)
                .ok_or_else(|| format!("the new whipsink refused a '{}' pad", pad_name))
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
        if let Err(e) = whipsink.sync_state_with_parent() {
            self.remove_current();
            return Err(format!("the new whipsink did not start: {}", e));
        }
        // Open the valves now, not when the session connects. A closed valve
        // holds back the caps and the buffers, and webrtcbin makes its offer
        // only once it has seen both, so a session behind closed valves never
        // connects: it would be judged "never connected" and rebuilt again,
        // forever. Upstream flows into the new session as it did into the first.
        self.set_dropping(false);
        Ok(())
    }
}
