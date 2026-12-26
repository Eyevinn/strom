//! A WHIP Input refuses a publisher whose video it cannot take, and takes one
//! that offers H.264 among other codecs (#1700).
//!
//! The refused offers are hand-written and POSTed through the app's router to a
//! running flow's endpoint, so no browser and no encoder are needed.
//!
//! The mixed offer is a real `whipclientsink` publisher's H.264 offer with VP8
//! added, as the first choice, on its way to the endpoint. That makes the offer
//! the same on every GStreamer version, and the publisher's H.264 has to come
//! out of the block decoded. It passes with or without the refusal: it guards
//! against refusing too much.
//!
//! Decoded video has stopped after a few frames in CI (#1730), so each cycle
//! counts the buffers at every stage from the publisher to the flow's sink, and
//! a cycle that falls short of its frames says where they stopped. It also
//! counts the packets the publisher hands its network sink, those the session
//! takes off the network and those on both sides of its jitterbuffer, and
//! prints the jitterbuffer's statistics and both `webrtcbin`s' states.
//!
//! The packets have stopped between the publisher's `nicesink` and the
//! session's `nicesrc` with both ends still connected, so a failing cycle also
//! prints when each ICE agent and `webrtcbin` changed state, and each
//! `webrtcbin`'s `get-stats`. It prints the kernel's view of the UDP socket of
//! each agent's selected local candidate and what the `Udp:` counters did over
//! the cycle, to tell whether the packets were sent, and whether a socket was
//! there to take them.
//!
//! The kernel's view has shown the session's socket full and no longer read, so
//! a failing cycle also counts both sides of every element the packets pass in
//! the session's `webrtcbin` between `nicesrc` and `rtpjitterbuffer`, with the
//! level of the queue there, and lists the threads of the process with what each
//! waits in.
//!
//! The receive chain has stopped with the jitterbuffer's first output, so a
//! failing cycle also counts the pads of the elements behind the jitterbuffer
//! in the session's `webrtcbin`, and prints when each source pad appeared there
//! and when the handlers of its `pad-added` returned.
//!
//! The stop has come with the first RED packet, on a second source pad of the
//! session's `webrtcbin`, so a failing cycle also says of each source pad of
//! that `webrtcbin` and of `whipserversrc` whether it is unlinked, blocked or
//! flowing. Every cycle prints one line with its RED count and source pads, to
//! compare the cycles that pass with those that fail.

use crate::common;
use crate::common::bounded::{run_within, Progress};

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::future::Future;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::Router;
use gstreamer as gst;
use gstreamer::prelude::*;
use strom::state::AppState;
use strom_types::block::{BlockInstance, Position};
use strom_types::element::{Element, Link};
use strom_types::{Flow, FlowId, PropertyValue, StromEvent};
use tokio::sync::broadcast::error::TryRecvError;
use tokio::sync::broadcast::Receiver;
use tower::ServiceExt;

const BLOCK_ID: &str = "whip";

/// Skipping on a missing element passes green and guards nothing, so CI sets
/// `STROM_REQUIRE_GST_PLUGINS=1` to turn a skip into a failure.
pub(crate) const REQUIRED: &[&str] = &[
    "whipserversrc",
    "webrtcbin",
    "nicesrc",
    "nicesink",
    "dtlssrtpenc",
    "appsrc",
    "decodebin",
    "tee",
];

/// A publisher's offer with one video section carrying `codecs`, as
/// `(payload type, encoding name)`. The ICE and DTLS values are syntactically
/// valid and never used.
fn video_offer(codecs: &[(u8, &str)]) -> String {
    let payloads: Vec<String> = codecs.iter().map(|(pt, _)| pt.to_string()).collect();
    let mut sdp = format!(
        "v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
a=msid-semantic: WMS stream0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF {}\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=ice-ufrag:abcd\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 7B:8B:F0:65:5F:78:E2:51:3B:AC:6F:F3:3F:46:1B:35:DC:B8:5F:64:1A:24:C2:43:F0:A1:58:D0:A1:2C:19:08\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=msid:stream0 track0\r\n\
a=rtcp-mux\r\n\
a=rtcp-rsize\r\n",
        payloads.join(" ")
    );
    for (pt, name) in codecs {
        sdp.push_str(&format!(
            "a=rtpmap:{pt} {name}/90000\r\na=rtcp-fb:{pt} nack\r\na=rtcp-fb:{pt} nack pli\r\n"
        ));
        if *name == "H264" {
            sdp.push_str(&format!(
                "a=fmtp:{pt} level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n"
            ));
        }
    }
    sdp.push_str("a=ssrc:2002 cname:test\r\na=ssrc:2002 msid:stream0 track0\r\n");
    sdp
}

/// A video-only WHIP Input with one slot.
fn whip_flow(endpoint_id: &str) -> Flow {
    let mut flow = Flow::new("whip_input_codec_refusal");
    let properties = HashMap::from([
        (
            "endpoint_id".to_string(),
            PropertyValue::String(endpoint_id.to_string()),
        ),
        (
            "mode".to_string(),
            PropertyValue::String("video".to_string()),
        ),
        ("max_sessions".to_string(), PropertyValue::Int(1)),
    ]);
    flow.blocks.push(BlockInstance {
        id: BLOCK_ID.to_string(),
        block_definition_id: "builtin.whip_input".to_string(),
        name: None,
        properties,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow
}

/// POST `offer` to the endpoint and return the status and the body.
async fn post_offer(router: &Router, endpoint_id: &str, offer: String) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/whip/{endpoint_id}"))
        .header("content-type", "application/sdp")
        .body(Body::from(offer))
        .expect("request");
    let response = tokio::time::timeout(Duration::from_secs(60), router.clone().oneshot(request))
        .await
        .expect("the WHIP POST did not answer within 60 s")
        .expect("router answers");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn video_in_an_unsupported_codec_is_refused_and_the_slot_freed() {
    gst::init().expect("gstreamer init");
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let endpoint_id = "codec-refused";
    let state = common::state::new();
    let flow = whip_flow(endpoint_id);
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");
    let router = strom::create_app_with_state(state.app()).await;
    let config = state
        .whip_session_manager()
        .get_endpoint_config(endpoint_id)
        .expect("start_flow registers the endpoint");

    for codec in ["VP8", "VP9", "H265"] {
        let offer = video_offer(&[(96, codec)]);
        let (status, body) = post_offer(&router, endpoint_id, offer).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{codec}: {body}");
        assert!(
            body.contains("H264"),
            "{codec}: the refusal does not name the supported codecs: {body}"
        );
        // The endpoint has one slot: it is free only if the refusal gave it back.
        let slot = config.allocate_slot("probe");
        assert_eq!(slot, Some(0), "{codec}: the refused POST kept its slot");
        config.release_slot(0, "probe");
    }

    state.stop_flow(&flow_id).await.expect("stop_flow failed");
}

/// Elements the publisher and the decoded output need on top of [`REQUIRED`].
pub(crate) const REQUIRED_FOR_MEDIA: &[&str] = &[
    "videotestsrc",
    "x264enc",
    "h264parse",
    "rtph264pay",
    "rtph264depay",
    "avdec_h264",
    "whipclientsink",
    "fakesink",
];

/// Publish cycles, each on a new flow pipeline, session and publisher.
const CYCLES: usize = 30;

/// Decoded frames a cycle waits for.
const FRAMES: usize = 10;

/// What one POST of an offer carried to the endpoint and got back.
struct Exchange {
    offer: String,
    status: StatusCode,
    answer: String,
}

/// The buffers seen at one point between the publisher and the flow's sink.
/// Times are milliseconds since the cycle started.
struct Stage {
    name: String,
    attached: AtomicBool,
    buffers: AtomicU64,
    first_ms: AtomicU64,
    last_ms: AtomicU64,
    /// The probes that count, to remove them again.
    probes: Mutex<Vec<(gst::glib::WeakRef<gst::Pad>, gst::PadProbeId)>>,
}

impl Stage {
    fn new(name: impl Into<String>) -> Arc<Stage> {
        Arc::new(Stage {
            name: name.into(),
            attached: AtomicBool::new(false),
            buffers: AtomicU64::new(0),
            first_ms: AtomicU64::new(u64::MAX),
            last_ms: AtomicU64::new(0),
            probes: Mutex::new(Vec::new()),
        })
    }

    /// Count `buffers` seen now. Runs inside pad probes: a clock read and
    /// atomics only.
    fn hit(&self, epoch: Instant, buffers: u64) {
        let now = epoch.elapsed().as_millis() as u64;
        self.buffers.fetch_add(buffers, Ordering::Relaxed);
        self.first_ms.fetch_min(now, Ordering::Relaxed);
        self.last_ms.store(now, Ordering::Relaxed);
    }

    /// Count every buffer that passes `pad`, once however often the pad is
    /// given. The probe holds the counter and nothing of GStreamer's.
    fn watch(self: &Arc<Self>, epoch: Instant, pad: &gst::Pad) {
        let mut probes = self.probes.lock().unwrap();
        if probes
            .iter()
            .any(|(watched, _)| watched.upgrade().as_ref() == Some(pad))
        {
            return;
        }
        let stage = self.clone();
        let probe = pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_pad, info| {
                let buffers = match &info.data {
                    Some(gst::PadProbeData::BufferList(list)) => list.len() as u64,
                    _ => 1,
                };
                stage.hit(epoch, buffers);
                gst::PadProbeReturn::Ok
            },
        );
        if let Some(probe) = probe {
            probes.push((pad.downgrade(), probe));
            self.attached.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a probe of this stage is on `pad`.
    fn watches(&self, pad: &gst::Pad) -> bool {
        let probes = self.probes.lock().unwrap();
        probes
            .iter()
            .any(|(watched, _)| watched.upgrade().as_ref() == Some(pad))
    }

    /// Remove the probes from the pads that are still there.
    fn unwatch(&self) {
        for (pad, probe) in self.probes.lock().unwrap().drain(..) {
            if let Some(pad) = pad.upgrade() {
                pad.remove_probe(probe);
            }
        }
    }

    /// [`Stage::watch`] on the element's static pad `name`, if it has one.
    fn watch_static(self: &Arc<Self>, epoch: Instant, element: &gst::Element, name: &str) {
        if let Some(pad) = element.static_pad(name) {
            self.watch(epoch, &pad);
        }
    }

    fn line(&self) -> String {
        let name = &self.name;
        if !self.attached.load(Ordering::Relaxed) {
            return format!("{name}: not watched, no probe was attached");
        }
        match self.buffers.load(Ordering::Relaxed) {
            0 => format!("{name}: no buffer"),
            buffers => format!(
                "{name}: {buffers} buffer(s), first at {} ms, last at {} ms",
                self.first_ms.load(Ordering::Relaxed),
                self.last_ms.load(Ordering::Relaxed)
            ),
        }
    }
}

/// The factories of the elements in the session's `webrtcbin` that packets pass
/// between `nicesrc` and `rtpjitterbuffer`, in that order. `rtprtxreceive` and
/// `rtpreddec` are there only with retransmission.
const CHAIN: [&str; 10] = [
    "capsfilter",
    "queue",
    "dtlssrtpdec",
    "dtlssrtpdemux",
    "srtpdec",
    "rtpsession",
    "rtprtxreceive",
    "rtpreddec",
    "rtpstorage",
    "rtpssrcdemux",
];

/// The pads on the way of an RTP packet, as `(factory, pad)`: each is there and
/// has counted buffers in a cycle that gets video through.
const CHAIN_RTP_PADS: [(&str, &str); 15] = [
    ("capsfilter", "sink"),
    ("capsfilter", "src"),
    ("queue", "sink"),
    ("queue", "src"),
    ("dtlssrtpdec", "sink"),
    ("dtlssrtpdemux", "sink"),
    ("dtlssrtpdemux", "rtp_src"),
    ("srtpdec", "rtp_sink"),
    ("srtpdec", "rtp_src"),
    ("dtlssrtpdec", "rtp_src"),
    ("rtpsession", "recv_rtp_sink"),
    ("rtpsession", "recv_rtp_src"),
    ("rtpstorage", "sink"),
    ("rtpstorage", "src"),
    ("rtpssrcdemux", "sink"),
];

/// The factories of the elements in the session's `webrtcbin` behind
/// `rtpjitterbuffer`, on the way to its output pad. Not all of them are there in
/// every session: the FEC and depayloader ones are looked for in case they are.
/// `rtprtxreceive` and `rtpreddec` sit before the jitterbuffer, in [`CHAIN`].
const AFTER_JITTERBUFFER: [&str; 5] = [
    "rtpptdemux",
    "rtpulpfecdec",
    "rtpfecdec",
    "rtph264depay",
    "rtpbin",
];

/// `factory` as it is named in [`AFTER_JITTERBUFFER`], if it is.
fn behind_jitterbuffer(factory: &str) -> Option<&'static str> {
    AFTER_JITTERBUFFER.into_iter().find(|&f| f == factory)
}

/// Whether `element` is in the bin that holds a `nicesrc`: `webrtcbin` has
/// other `capsfilter`s and `queue`s than those behind its `nicesrc`.
fn beside_nicesrc(element: &gst::Element) -> bool {
    element
        .parent()
        .and_then(|parent| parent.downcast::<gst::Bin>().ok())
        .is_some_and(|bin| {
            bin.children()
                .iter()
                .any(|child| child.factory().is_some_and(|f| f.name() == "nicesrc"))
        })
}

/// The buffers at one pad of an element of the [`CHAIN`] or of
/// [`AFTER_JITTERBUFFER`].
struct ChainPad {
    factory: &'static str,
    pad: String,
    /// To read the pad's payload type when the cycle fails.
    weak: gst::glib::WeakRef<gst::Pad>,
    /// The element's place in its list, then whether this is a source pad.
    order: (usize, bool),
    stage: Arc<Stage>,
}

/// The payload type and encoding in the caps of `pad`, as text to put after its
/// count, or nothing where the caps name no payload type.
fn payload_text(pad: &gst::Pad) -> String {
    pad.current_caps()
        .and_then(|caps| {
            let structure = caps.structure(0)?;
            let payload = structure.get::<i32>("payload").ok()?;
            let encoding = structure.get::<String>("encoding-name");
            let encoding = encoding.unwrap_or_else(|_| "unnamed".to_string());
            Some(format!(", payload type {payload} ({encoding})"))
        })
        .unwrap_or_default()
}

/// A [`Stage`] for every pad of every element it is given.
#[derive(Clone, Default)]
struct Chain(Arc<Mutex<Vec<ChainPad>>>);

impl Chain {
    /// Count at every pad of `element`, those it has and those it gets.
    fn watch_element(&self, epoch: Instant, factory: &'static str, element: &gst::Element) {
        let chain = self.clone();
        element.connect_pad_added(move |element, pad| {
            chain.watch_pad(epoch, factory, element, pad);
        });
        for pad in element.pads() {
            self.watch_pad(epoch, factory, element, &pad);
        }
    }

    /// Count at `pad`, once however often it is given.
    fn watch_pad(
        &self,
        epoch: Instant,
        factory: &'static str,
        element: &gst::Element,
        pad: &gst::Pad,
    ) {
        let Ok(mut pads) = self.0.lock() else {
            return;
        };
        if pads.iter().any(|known| known.stage.watches(pad)) {
            return;
        }
        let name = pad.name().to_string();
        let source = pad.direction() == gst::PadDirection::Src;
        let place = |of: &str| {
            let mut factories = CHAIN.iter().chain(AFTER_JITTERBUFFER.iter());
            factories.position(|f| *f == of).unwrap_or(usize::MAX)
        };
        // What leaves the dtlssrtpdec bin has been through its children.
        let order = if factory == "dtlssrtpdec" && source {
            (place("srtpdec"), true)
        } else {
            (place(factory), source)
        };
        let stage = Stage::new(format!("session: {} {name}", element.name()));
        // Buffer probe: to see at which pad a failing cycle's packets stop.
        stage.watch(epoch, pad);
        pads.push(ChainPad {
            factory,
            pad: name,
            weak: pad.downgrade(),
            order,
            stage,
        });
    }

    /// The counts, in the order packets pass the elements.
    fn lines(&self) -> Vec<String> {
        let pads = self.0.lock().unwrap();
        let mut ordered: Vec<&ChainPad> = pads.iter().collect();
        ordered.sort_by(|a, b| (a.order, &a.pad).cmp(&(b.order, &b.pad)));
        ordered
            .iter()
            .map(|pad| {
                let behind = AFTER_JITTERBUFFER.contains(&pad.factory) && pad.order.1;
                let payload = pad.weak.upgrade().filter(|_| behind);
                let payload = payload.map_or_else(String::new, |pad| payload_text(&pad));
                format!("{}{payload}", pad.stage.line())
            })
            .collect()
    }

    /// The [`CHAIN_RTP_PADS`] that are missing or have counted nothing.
    fn silent(&self) -> Vec<String> {
        let pads = self.0.lock().unwrap();
        CHAIN_RTP_PADS
            .into_iter()
            .filter(|(factory, name)| {
                !pads.iter().any(|pad| {
                    pad.factory == *factory
                        && pad.pad == *name
                        && pad.stage.buffers.load(Ordering::Relaxed) > 0
                })
            })
            .map(|(factory, name)| format!("session: {factory} {name}"))
            .collect()
    }

    /// The counter at `pad`, if it is watched.
    fn stage_of(&self, pad: &gst::Pad) -> Option<Arc<Stage>> {
        let pads = self.0.lock().unwrap();
        pads.iter()
            .find(|known| known.stage.watches(pad))
            .map(|known| known.stage.clone())
    }

    /// The buffers counted at the pads named `pad` of the elements of
    /// `factory`, with the payload type in the caps of the first that names one.
    /// `None` where no such pad is watched.
    fn count_at(&self, factory: &str, pad: &str) -> Option<(u64, String)> {
        let pads = self.0.lock().unwrap();
        let mut found = None;
        for known in pads.iter() {
            if known.factory != factory || known.pad != pad {
                continue;
            }
            let (buffers, payload) = found.get_or_insert((0, String::new()));
            *buffers += known.stage.buffers.load(Ordering::Relaxed);
            if payload.is_empty() {
                if let Some(pad) = known.weak.upgrade() {
                    *payload = payload_text(&pad);
                }
            }
        }
        found
    }

    /// Whether any pad of an element of `factory` has counted a buffer.
    fn counted_any(&self, factory: &str) -> bool {
        let pads = self.0.lock().unwrap();
        pads.iter()
            .any(|pad| pad.factory == factory && pad.stage.buffers.load(Ordering::Relaxed) > 0)
    }

    /// The watched pads by element and name, in the order they were first seen.
    fn names(&self) -> Vec<String> {
        let pads = self.0.lock().unwrap();
        pads.iter()
            .map(|pad| pad.stage.name.trim_start_matches("session: ").to_string())
            .collect()
    }

    fn unwatch(&self) {
        for pad in self.0.lock().unwrap().iter() {
            pad.stage.unwatch();
        }
    }
}

/// What GStreamer says of `pad`: its links and blocks, the last flow result and
/// the caps.
fn pad_state(pad: &gst::Pad) -> String {
    let caps = pad
        .current_caps()
        .map_or_else(|| "none".to_string(), |caps| caps.to_string());
    format!(
        "linked {}, blocked {}, blocking {}, last flow result {:?}, caps {caps}",
        pad.is_linked(),
        pad.is_blocked(),
        pad.is_blocking(),
        pad.last_flow_result()
    )
}

/// Whether a push on the source pad `pad` has not returned. An idle probe runs
/// inside `add_probe` where the pad is idle, and only later where it is not.
fn push_pending(pad: &gst::Pad) -> bool {
    let idle = Arc::new(AtomicBool::new(false));
    let seen = idle.clone();
    // Not a buffer probe: it asks whether the pad is idle and is removed at
    // once, and only a failing cycle asks.
    let probe = pad.add_probe(gst::PadProbeType::IDLE, move |_, _| {
        seen.store(true, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    let pending = !idle.load(Ordering::Relaxed);
    if let Some(probe) = probe {
        pad.remove_probe(probe);
    }
    pending
}

/// In plain words, whether the source pad `pad` is unlinked, blocked or flowing.
/// `last_ms` is when the last buffer was counted there.
fn pad_verdict(pad: &gst::Pad, last_ms: Option<u64>, now_ms: u64) -> String {
    if !pad.is_linked() {
        return "unlinked".to_string();
    }
    if pad.is_blocking() {
        return "blocked: a pad probe holds its data".to_string();
    }
    let age = last_ms.map(|last| now_ms.saturating_sub(last));
    // The publisher sends 30 frames a second.
    if let Some(age) = age.filter(|&age| age < 1000) {
        return format!("linked and flowing: last buffer {age} ms ago");
    }
    let since = age.map_or_else(
        || "no buffer counted".to_string(),
        |age| format!("no buffer for {age} ms"),
    );
    if push_pending(pad) {
        format!("blocked: linked, and a push on it has not returned ({since})")
    } else {
        format!("linked and not blocked, but not flowing: no push is in progress ({since})")
    }
}

/// The handler connected for one element, to disconnect it again.
type PadHandler = (gst::glib::WeakRef<gst::Element>, gst::glib::SignalHandlerId);

/// When source pads appeared in the session's `webrtcbin`, and when the handlers
/// of `pad-added` connected before the test's had returned. The handlers hold the
/// text and nothing of GStreamer's.
#[derive(Clone, Default)]
struct PadLog {
    lines: Arc<Mutex<Vec<String>>>,
    watched: Arc<Mutex<Vec<PadHandler>>>,
}

/// `pad` of `element`, with the element's factory.
fn pad_label(element: &gst::Element, pad: &gst::Pad) -> String {
    let factory = element
        .factory()
        .map_or_else(|| "none".to_string(), |f| f.name().to_string());
    format!("{} ({factory}) {}", element.name(), pad.name())
}

impl PadLog {
    /// Note when the `pad-added` handlers connected to `element` before this one
    /// have returned for a source pad. Handlers run in the order they were
    /// connected, so a handler that never returns leaves no line here.
    fn watch_element(&self, epoch: Instant, element: &gst::Element) {
        let Ok(mut watched) = self.watched.lock() else {
            return;
        };
        if watched
            .iter()
            .any(|(known, _)| known.upgrade().as_ref() == Some(element))
        {
            return;
        }
        let lines = self.lines.clone();
        let handler = element.connect_pad_added(move |element, pad| {
            if pad.direction() == gst::PadDirection::Src {
                let label = pad_label(element, pad);
                let text = format!("pad-added handlers ahead of the test's returned: {label}");
                note(&lines, epoch, text);
            }
        });
        watched.push((element.downgrade(), handler));
    }

    /// Follow every source pad of `webrtcbin` and of the elements in it, as they
    /// appear. Pads that are there already are not noted.
    fn watch_webrtcbin(&self, epoch: Instant, webrtcbin: &gst::Element) {
        let Some(bin) = webrtcbin.downcast_ref::<gst::Bin>() else {
            let text = "webrtcbin is not a bin, its pads are not followed".to_string();
            note(&self.lines, epoch, text);
            return;
        };
        // `webrtcbin` itself: its `pad-added` is what hands the media on. First,
        // because one element is watched once.
        self.watch_element(epoch, webrtcbin);
        // `pad-added` handlers connected before the test's run before anything
        // the test can connect to that signal. A pad gets its parent just
        // before `pad-added` is emitted for it, and `deep-notify` reports that,
        // so this is the time of the emission.
        // Two threads giving pads parents at once can merge their reports
        // (`deep-notify` does not recurse); the `returned` line is still there.
        let lines = self.lines.clone();
        let handler = webrtcbin.connect("deep-notify::parent", false, move |values| {
            let object = values.get(1).and_then(|v| v.get::<gst::Object>().ok())?;
            let pad = object.downcast::<gst::Pad>().ok()?;
            if pad.direction() == gst::PadDirection::Src {
                // The parent of a ghost pad's inner pad is no element.
                let parent = pad.parent()?.downcast::<gst::Element>().ok()?;
                let label = pad_label(&parent, &pad);
                let text = format!("pad appeared, pad-added next: {label}");
                note(&lines, epoch, text);
            }
            None
        });
        if let Ok(mut watched) = self.watched.lock() {
            watched.push((webrtcbin.downgrade(), handler));
        }
        let there_already = Arc::new(AtomicBool::new(true));
        let adding = there_already.clone();
        let log = self.clone();
        for_each_element(bin, move |element| {
            log.watch_element(epoch, element);
            if adding.load(Ordering::Relaxed) {
                return;
            }
            // Pads an element has when it is added get their parent before
            // the element is in the bin, so `deep-notify` misses them.
            for pad in element.src_pads() {
                let label = pad_label(element, &pad);
                let text = format!("element added with pad: {label}");
                note(&log.lines, epoch, text);
            }
        });
        there_already.store(false, Ordering::Relaxed);
    }

    /// Disconnect every handler whose element is still there.
    fn unwatch(&self) {
        for (element, handler) in self.watched.lock().unwrap().drain(..) {
            if let Some(element) = element.upgrade() {
                element.disconnect(handler);
            }
        }
    }

    fn report(&self) -> String {
        let mut report = String::from("  pads created in the session webrtcbin:\n");
        let lines = self.lines.lock().unwrap();
        if lines.is_empty() {
            report.push_str("    nothing noted\n");
        }
        for line in lines.iter() {
            let _ = writeln!(report, "    {line}");
        }
        report.push_str(
            "  reading it: \"appeared\" with no \"returned\" for the same pad: a pad-added \
             handler has not returned; whipserversrc's lines cover Strom's handler\n",
        );
        report
    }
}

/// Elements a failing cycle reads properties from, held weakly.
#[derive(Clone, Default)]
struct Elements(Arc<Mutex<Vec<gst::glib::WeakRef<gst::Element>>>>);

impl Elements {
    fn add(&self, element: &gst::Element) {
        let mut elements = self.0.lock().unwrap();
        if !elements
            .iter()
            .any(|known| known.upgrade().as_ref() == Some(element))
        {
            elements.push(element.downgrade());
        }
    }

    /// Those that are still there.
    fn live(&self) -> Vec<gst::Element> {
        let elements = self.0.lock().unwrap();
        elements
            .iter()
            .filter_map(|known| known.upgrade())
            .collect()
    }
}

/// The keys [`Timeline::silent`] looks for: what a cycle that gets video
/// through has on both sides. A signal or property that is not there is noted
/// under the same key, as absent. Gathering is left out: the session's can be
/// over before its `webrtcbin` is watched.
const ICE_EVENTS: [&str; 6] = [
    "publisher webrtcbin ice-connection-state:",
    "publisher NiceAgent component-state-changed:",
    "publisher NiceAgent new-selected-pair:",
    "session webrtcbin ice-connection-state:",
    "session NiceAgent component-state-changed:",
    "session NiceAgent new-selected-pair:",
];

/// The handlers connected for one element.
struct Watched {
    element: gst::glib::WeakRef<gst::Element>,
    /// Whether the handlers are on the element's `agent`, not on the element.
    on_agent: bool,
    handlers: Vec<gst::glib::SignalHandlerId>,
}

/// What both `webrtcbin`s and their ICE agents reported during one cycle, with
/// the time of each report. The handlers hold the text and nothing of
/// GStreamer's.
#[derive(Clone, Default)]
struct Timeline {
    lines: Arc<Mutex<Vec<String>>>,
    watched: Arc<Mutex<Vec<Watched>>>,
}

/// Add `text` to `lines` with the time. Runs inside signal handlers, so it does
/// not panic.
fn note(lines: &Mutex<Vec<String>>, epoch: Instant, text: String) {
    if let Ok(mut lines) = lines.lock() {
        lines.push(format!("{} ms: {text}", epoch.elapsed().as_millis()));
    }
}

/// The `guint` argument `index` of a signal, as text.
fn number_arg(values: &[gst::glib::Value], index: usize) -> String {
    values
        .get(index)
        .and_then(|value| value.get::<u32>().ok())
        .map_or_else(|| "unreadable".to_string(), |number| number.to_string())
}

/// The string argument `index` of a signal.
fn string_arg(values: &[gst::glib::Value], index: usize) -> String {
    values
        .get(index)
        .and_then(|value| value.get::<String>().ok())
        .unwrap_or_else(|| "unreadable".to_string())
}

/// The `NiceAgent` of a `nicesrc` or `nicesink`.
fn agent_of(element: &gst::Element) -> Option<gst::glib::Object> {
    element.find_property("agent")?;
    element
        .property_value("agent")
        .get::<gst::glib::Object>()
        .ok()
}

impl Timeline {
    /// Note the ICE state changes of `webrtcbin`, once however often it is
    /// given.
    fn watch_webrtcbin(&self, epoch: Instant, side: &'static str, webrtcbin: &gst::Element) {
        let mut watched = self.watched.lock().unwrap();
        if watched
            .iter()
            .any(|w| !w.on_agent && w.element.upgrade().as_ref() == Some(webrtcbin))
        {
            return;
        }
        let mut handlers = Vec::new();
        for property in ["ice-connection-state", "ice-gathering-state"] {
            if webrtcbin.find_property(property).is_none() {
                let text = format!("{side} webrtcbin {property}: absent");
                note(&self.lines, epoch, text);
                continue;
            }
            let lines = self.lines.clone();
            handlers.push(
                webrtcbin.connect_notify(Some(property), move |webrtcbin, _| {
                    let value = property_text(webrtcbin, property);
                    note(
                        &lines,
                        epoch,
                        format!("{side} webrtcbin {property}: {value}"),
                    );
                }),
            );
            // A change made before the handler was there is not reported.
            let value = property_text(webrtcbin, property);
            let text = format!("{side} webrtcbin when watched, {property} is {value}");
            note(&self.lines, epoch, text);
        }
        watched.push(Watched {
            element: webrtcbin.downgrade(),
            on_agent: false,
            handlers,
        });
    }

    /// Note the component states and selected pairs of the agent behind a
    /// `nicesrc` or `nicesink`, once however many elements share it.
    fn watch_agent(&self, epoch: Instant, side: &'static str, element: &gst::Element) {
        if element.find_property("agent").is_none() {
            for signal in ["component-state-changed", "new-selected-pair"] {
                let text = format!("{side} NiceAgent {signal}: absent, no agent property");
                note(&self.lines, epoch, text);
            }
            return;
        }
        let Some(agent) = agent_of(element) else {
            let text = format!("{side} {}: no agent to watch", element.name());
            note(&self.lines, epoch, text);
            return;
        };
        let mut watched = self.watched.lock().unwrap();
        let same_agent = |w: &Watched| {
            let other = w.element.upgrade().and_then(|element| agent_of(&element));
            w.on_agent && other.as_ref() == Some(&agent)
        };
        if watched.iter().any(same_agent) {
            return;
        }
        let mut handlers = Vec::new();
        for signal in ["component-state-changed", "new-selected-pair"] {
            if gst::glib::subclass::signal::SignalId::lookup(signal, agent.type_()).is_none() {
                let text = format!("{side} NiceAgent {signal}: absent");
                note(&self.lines, epoch, text);
                continue;
            }
            let lines = self.lines.clone();
            handlers.push(agent.connect(signal, false, move |values| {
                // The arguments after the agent: stream, component, and then
                // the state or the two foundations of the pair.
                let detail = if signal == "component-state-changed" {
                    let state = number_arg(values, 3);
                    let name = match state.as_str() {
                        "0" => "disconnected",
                        "1" => "gathering",
                        "2" => "connecting",
                        "3" => "connected",
                        "4" => "ready",
                        "5" => "failed",
                        _ => "unknown",
                    };
                    format!("state {state} ({name})")
                } else {
                    format!(
                        "local foundation {}, remote foundation {}",
                        string_arg(values, 3),
                        string_arg(values, 4)
                    )
                };
                let text = format!(
                    "{side} NiceAgent {signal}: stream {}, component {}, {detail}",
                    number_arg(values, 1),
                    number_arg(values, 2)
                );
                note(&lines, epoch, text);
                None
            }));
        }
        watched.push(Watched {
            element: element.downgrade(),
            on_agent: true,
            handlers,
        });
    }

    /// Disconnect every handler whose object is still there.
    fn unwatch(&self) {
        for watched in self.watched.lock().unwrap().drain(..) {
            let Some(element) = watched.element.upgrade() else {
                continue;
            };
            if !watched.on_agent {
                for handler in watched.handlers {
                    element.disconnect(handler);
                }
            } else if let Some(agent) = agent_of(&element) {
                for handler in watched.handlers {
                    agent.disconnect(handler);
                }
            }
        }
    }

    /// The [`ICE_EVENTS`] nothing was noted for.
    fn silent(&self) -> Vec<&'static str> {
        let lines = self.lines.lock().unwrap();
        ICE_EVENTS
            .into_iter()
            .filter(|key| !lines.iter().any(|line| line.contains(key)))
            .collect()
    }

    fn report(&self) -> String {
        let mut report = String::from("  ICE timeline:\n");
        let lines = self.lines.lock().unwrap();
        if lines.is_empty() {
            report.push_str("    nothing noted\n");
        }
        for line in lines.iter() {
            let _ = writeln!(report, "    {line}");
        }
        report
    }
}

/// Every entry of `webrtcbin`'s `get-stats`, one line each: among them the
/// transports, the candidate pairs, the local and remote candidates and the
/// RTP streams with their packet and byte counts. The port of each selected
/// local candidate is added to `ports`.
fn webrtc_stats(
    side: &'static str,
    webrtcbin: &gst::Element,
    ports: &mut Vec<(&'static str, u32)>,
) -> String {
    if gst::glib::subclass::signal::SignalId::lookup("get-stats", webrtcbin.type_()).is_none() {
        return format!("  {side} get-stats: absent\n");
    }
    let promise = gst::Promise::new();
    let pad_none: Option<&gst::Pad> = None;
    webrtcbin.emit_by_name::<()>("get-stats", &[&pad_none, &promise]);
    // `wait` has no deadline of its own. Interrupting a promise that has its
    // reply does nothing.
    let interrupt = promise.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(5));
        interrupt.interrupt();
    });
    let result = promise.wait();
    if !matches!(result, gst::PromiseResult::Replied) {
        return format!("  {side} get-stats: no reply within 5 s ({result:?})\n");
    }
    let Some(reply) = promise.get_reply() else {
        return format!("  {side} get-stats: empty reply\n");
    };
    let mut lines = format!("  {side} get-stats:\n");
    let entries: Vec<gst::Structure> = reply
        .iter()
        .filter_map(|(_, value)| value.get::<gst::Structure>().ok())
        .collect();
    for entry in &entries {
        let _ = writeln!(lines, "    {entry:?}");
    }
    for port in local_ports(&entries) {
        if !ports.contains(&(side, port)) {
            ports.push((side, port));
        }
    }
    // Say what this GStreamer version does not report.
    for (what, field) in [
        ("selected candidate pair", "local-candidate-id"),
        ("local and remote candidates", "candidate-type"),
        ("outbound RTP counts", "packets-sent"),
        ("inbound RTP counts", "packets-received"),
    ] {
        if !entries.iter().any(|entry| entry.has_field(field)) {
            let _ = writeln!(lines, "    {what}: absent (no entry has {field})");
        }
    }
    lines
}

/// The ports of the local candidates in a selected pair, or of every local
/// candidate if no pair names one.
fn local_ports(entries: &[gst::Structure]) -> Vec<u32> {
    let selected: Vec<String> = entries
        .iter()
        .filter(|entry| entry.name() == "candidate-pair")
        .filter_map(|entry| entry.get::<String>("local-candidate-id").ok())
        .collect();
    let locals: Vec<(bool, u32)> = entries
        .iter()
        .filter(|entry| entry.name() == "local-candidate")
        .filter_map(|entry| {
            let port = entry.get::<u32>("port").ok()?;
            let id = entry.get::<String>("id");
            Some((id.is_ok_and(|id| selected.contains(&id)), port))
        })
        .collect();
    let any_selected = locals.iter().any(|(is_selected, _)| *is_selected);
    locals
        .into_iter()
        .filter(|(is_selected, _)| *is_selected || !any_selected)
        .map(|(_, port)| port)
        .collect()
}

/// The `Udp:` counters of `/proc/net/snmp`, by name. They count every IPv4 UDP
/// socket in the network namespace. `None` where the file cannot be read.
fn udp_counters() -> Option<HashMap<String, u64>> {
    let snmp = std::fs::read_to_string("/proc/net/snmp").ok()?;
    let mut lines = snmp.lines().filter_map(|line| line.strip_prefix("Udp:"));
    let names = lines.next()?.split_whitespace();
    let values = lines.next()?.split_whitespace();
    Some(
        names
            .zip(values)
            .filter_map(|(name, value)| Some((name.to_string(), value.parse().ok()?)))
            .collect(),
    )
}

/// The lines of `table`, the text of `/proc/net/udp` or `udp6`, for the sockets
/// bound to `port`.
fn udp_sockets(table: &str, port: u32) -> Vec<String> {
    let suffix = format!(":{port:04X}");
    let queue = |hex: Option<&str>| {
        hex.and_then(|hex| u64::from_str_radix(hex, 16).ok())
            .map_or_else(|| "absent".to_string(), |bytes| bytes.to_string())
    };
    table
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let local = fields.get(1).filter(|local| local.ends_with(&suffix))?;
            let queues = fields.get(4).and_then(|field| field.split_once(':'));
            Some(format!(
                "local {local}: rx_queue {}, tx_queue {}, drops {}",
                queue(queues.map(|(_, rx)| rx)),
                queue(queues.map(|(tx, _)| tx)),
                fields.get(12).copied().unwrap_or("absent")
            ))
        })
        .collect()
}

/// The sockets behind `ports`, what the UDP counters did since `at_start`, and
/// how to read both.
fn udp_report(ports: &[(&str, u32)], at_start: Option<&HashMap<String, u64>>) -> String {
    let tables =
        ["/proc/net/udp", "/proc/net/udp6"].map(|path| (path, std::fs::read_to_string(path).ok()));
    let mut report = String::from("  UDP sockets of the local candidates:\n");
    for side in ["publisher", "session"] {
        if !ports.iter().any(|(of, _)| *of == side) {
            let _ = writeln!(report, "    {side}: local candidate port absent");
        }
    }
    for (side, port) in ports {
        let _ = writeln!(report, "    {side}, port {port} ({port:04X}):");
        let mut found = false;
        for (path, table) in &tables {
            let Some(table) = table else {
                let _ = writeln!(report, "      {path}: absent");
                continue;
            };
            for socket in udp_sockets(table, *port) {
                found = true;
                let _ = writeln!(report, "      {path}: {socket}");
            }
        }
        if !found && tables.iter().any(|(_, table)| table.is_some()) {
            report.push_str("      no socket\n");
        }
    }
    report.push_str(
        "  Udp: counters of /proc/net/snmp, change since the cycle started \
         (process-wide at least: other tests run at the same time):\n",
    );
    let now = udp_counters();
    for name in [
        "InDatagrams",
        "NoPorts",
        "InErrors",
        "RcvbufErrors",
        "SndbufErrors",
        "OutDatagrams",
    ] {
        let change = now
            .as_ref()
            .and_then(|now| now.get(name))
            .zip(at_start.and_then(|then| then.get(name)))
            .and_then(|(now, then)| now.checked_sub(*then));
        let _ = match change {
            Some(change) => writeln!(report, "    {name}: +{change}"),
            None => writeln!(report, "    {name}: absent"),
        };
    }
    report.push_str(
        "  reading it: no socket, or NoPorts rising: the socket is gone or rebound; \
         rx_queue full or drops rising: libnice stopped reading; \
         SndbufErrors or tx_queue rising: sends are dropped\n",
    );
    report
}

/// The threads of this process with their name, state and the kernel function
/// each waits in. Those named after one of `nicesrcs`, or with `nice` in the
/// name, are listed one by one; the rest are counted by what they have in
/// common. A name is cut at 15 bytes by the kernel.
fn thread_report(nicesrcs: &[String]) -> String {
    let mut report = String::from("  threads of this process, the session's first:\n");
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        report.push_str("    /proc/self/task: absent\n");
        return report;
    };
    let mut rest: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for task in tasks.flatten() {
        let read = |file: &str| {
            std::fs::read_to_string(task.path().join(file))
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "absent".to_string())
        };
        let comm = read("comm");
        // "<tid> (<comm>) <state> ...", and comm may hold a parenthesis.
        let stat = read("stat");
        let state = stat
            .rsplit_once(") ")
            .and_then(|(_, after)| after.split_whitespace().next())
            .unwrap_or("absent")
            .to_string();
        let wchan = read("wchan");
        if comm.contains("nice") || nicesrcs.iter().any(|name| comm.contains(name.as_str())) {
            let tid = task.file_name();
            let _ = writeln!(
                report,
                "    tid {}: {comm}: state {state}, wchan {wchan}",
                tid.to_string_lossy()
            );
        } else {
            *rest.entry((comm, state, wchan)).or_default() += 1;
        }
    }
    report.push_str("  the other threads:\n");
    for ((comm, state, wchan), count) in rest {
        let _ = writeln!(report, "    {count} x {comm}: state {state}, wchan {wchan}");
    }
    report
}

/// Call `f` on every element in `root`, now and as it grows. An element added
/// may be a bin that already holds its children, so those are walked too. `f`
/// may see an element more than once.
fn for_each_element(root: &gst::Bin, f: impl Fn(&gst::Element) + Send + Sync + 'static) {
    fn walk(bin: &gst::Bin, f: &impl Fn(&gst::Element)) {
        let mut iter = bin.iterate_recurse();
        while let Err(gst::IteratorError::Resync) = iter.foreach(|element| f(&element)) {
            iter.resync();
        }
    }
    let f = Arc::new(f);
    let added = f.clone();
    root.connect("deep-element-added", false, move |values| {
        let element = values.get(2).and_then(|v| v.get::<gst::Element>().ok())?;
        added(&element);
        if let Some(bin) = element.downcast_ref::<gst::Bin>() {
            walk(bin, added.as_ref());
        }
        None
    });
    walk(root, f.as_ref());
}

/// The value of the property `name` as text, or that the element has none.
fn property_text(element: &gst::Element, name: &str) -> String {
    if element.find_property(name).is_none() {
        return "absent".to_string();
    }
    element
        .property_value(name)
        .serialize()
        .map_or_else(|_| "unreadable".to_string(), |value| value.to_string())
}

/// One cycle's [`Stage`]s, in the order media passes them.
struct Stages {
    epoch: Instant,
    encoded: Arc<Stage>,
    publisher_sink: Arc<Stage>,
    wire_out: Arc<Stage>,
    wire_in: Arc<Stage>,
    jitterbuffer_in: Arc<Stage>,
    jitterbuffer_out: Arc<Stage>,
    webrtcbin: Arc<Stage>,
    appsink: Arc<Stage>,
    appsrc: Arc<Stage>,
    depayloaded: Arc<Stage>,
    decoder_in: Arc<Stage>,
    decoded: Arc<Stage>,
    flow_sink: Arc<Stage>,
    publisher_webrtcbins: Elements,
    session_webrtcbins: Elements,
    session_jitterbuffers: Elements,
    session_nicesrcs: Elements,
    session_queues: Elements,
    session_whipserversrcs: Elements,
    /// The source pads of the session's `webrtcbin` and `whipserversrc`.
    source_pads: Chain,
    chain: Chain,
    after_jitterbuffer: Chain,
    pads: PadLog,
    timeline: Timeline,
    /// [`udp_counters`] when the cycle started.
    udp_at_start: Option<HashMap<String, u64>>,
}

impl Stages {
    fn new() -> Stages {
        Stages {
            epoch: Instant::now(),
            encoded: Stage::new("publisher: x264enc out (frames)"),
            publisher_sink: Stage::new("publisher: into whipclientsink (frames)"),
            wire_out: Stage::new("publisher: into nicesink (packets, DTLS and RTCP included)"),
            wire_in: Stage::new("session: nicesrc out (packets, DTLS and RTCP included)"),
            jitterbuffer_in: Stage::new("session: into rtpjitterbuffer (RTP packets)"),
            jitterbuffer_out: Stage::new("session: rtpjitterbuffer out (RTP packets)"),
            webrtcbin: Stage::new("session: webrtcbin out (RTP packets)"),
            appsink: Stage::new("session: into the appsink (RTP packets)"),
            appsrc: Stage::new("slot: appsrc into decodebin (RTP packets)"),
            depayloaded: Stage::new("slot: depayloader out"),
            decoder_in: Stage::new("slot: into the video decoder"),
            decoded: Stage::new("slot: decodebin video out (frames)"),
            flow_sink: Stage::new("flow: fakesink (frames)"),
            publisher_webrtcbins: Elements::default(),
            session_webrtcbins: Elements::default(),
            session_jitterbuffers: Elements::default(),
            session_nicesrcs: Elements::default(),
            session_queues: Elements::default(),
            session_whipserversrcs: Elements::default(),
            source_pads: Chain::default(),
            chain: Chain::default(),
            after_jitterbuffer: Chain::default(),
            pads: PadLog::default(),
            timeline: Timeline::default(),
            udp_at_start: udp_counters(),
        }
    }

    fn all(&self) -> [&Arc<Stage>; 13] {
        [
            &self.encoded,
            &self.publisher_sink,
            &self.wire_out,
            &self.wire_in,
            &self.jitterbuffer_in,
            &self.jitterbuffer_out,
            &self.webrtcbin,
            &self.appsink,
            &self.appsrc,
            &self.depayloaded,
            &self.decoder_in,
            &self.decoded,
            &self.flow_sink,
        ]
    }

    /// Watch what `whipclientsink` sends. Its `webrtcbin` is in a pipeline of
    /// the session's own, announced before the `webrtcbin` is added to it.
    fn watch_publisher(&self, whipclientsink: &gst::Element) {
        let epoch = self.epoch;
        let wire_out = self.wire_out.clone();
        let webrtcbins = self.publisher_webrtcbins.clone();
        let timeline = self.timeline.clone();
        whipclientsink.connect("consumer-pipeline-created", false, move |values| {
            let pipeline = values.get(2).and_then(|v| v.get::<gst::Pipeline>().ok())?;
            let wire_out = wire_out.clone();
            let webrtcbins = webrtcbins.clone();
            let timeline = timeline.clone();
            for_each_element(pipeline.upcast_ref(), move |element| {
                let Some(factory) = element.factory() else {
                    return;
                };
                if factory.name() == "nicesink" {
                    wire_out.watch_static(epoch, element, "sink");
                    timeline.watch_agent(epoch, "publisher", element);
                } else if factory.name() == "nicesrc" {
                    timeline.watch_agent(epoch, "publisher", element);
                } else if factory.name() == "webrtcbin" {
                    webrtcbins.add(element);
                    timeline.watch_webrtcbin(epoch, "publisher", element);
                }
            });
            None
        });
    }

    /// Watch the slot's chain in the flow pipeline, before anything is in it.
    fn watch_slot(&self, appsrc: &gst::Element, decodebin: &gst::Element) {
        let epoch = self.epoch;
        self.appsrc.watch_static(epoch, appsrc, "src");

        let decoded = self.decoded.clone();
        decodebin.connect_pad_added(move |_, pad| {
            if pad.direction() == gst::PadDirection::Src {
                decoded.watch(epoch, pad);
            }
        });

        // What decodebin plugs, to tell a stop in the depayloader or parser
        // from one in the decoder.
        let depayloaded = self.depayloaded.clone();
        let decoder_in = self.decoder_in.clone();
        if let Some(bin) = decodebin.downcast_ref::<gst::Bin>() {
            bin.connect_element_added(move |_, element| {
                let Some(factory) = element.factory() else {
                    return;
                };
                let Some(klass) = factory.metadata(gst::ELEMENT_METADATA_KLASS) else {
                    return;
                };
                if klass.contains("Depayloader") {
                    depayloaded.watch_static(epoch, element, "src");
                } else if klass.contains("Decoder") && klass.contains("Video") {
                    decoder_in.watch_static(epoch, element, "sink");
                }
            });
        }
    }

    /// Watch a session's pipeline. Called before the publisher has its answer,
    /// so no media has reached the session yet.
    fn watch_session(&self, session: &gst::Pipeline) {
        let epoch = self.epoch;

        let appsink = self.appsink.clone();
        session.connect_element_added(move |_, element| {
            if element.factory().is_some_and(|f| f.name() == "appsink") {
                appsink.watch_static(epoch, element, "sink");
            }
        });

        // The jitterbuffer is added when the first RTP packet arrives.
        let wire_in = self.wire_in.clone();
        let jitterbuffer_in = self.jitterbuffer_in.clone();
        let jitterbuffer_out = self.jitterbuffer_out.clone();
        let jitterbuffers = self.session_jitterbuffers.clone();
        let nicesrcs = self.session_nicesrcs.clone();
        let queues = self.session_queues.clone();
        let chain = self.chain.clone();
        let after_jitterbuffer = self.after_jitterbuffer.clone();
        let timeline = self.timeline.clone();
        for_each_element(session.upcast_ref(), move |element| {
            let Some(factory) = element.factory() else {
                return;
            };
            if factory.name() == "nicesrc" {
                wire_in.watch_static(epoch, element, "src");
                nicesrcs.add(element);
                timeline.watch_agent(epoch, "session", element);
            } else if factory.name() == "nicesink" {
                timeline.watch_agent(epoch, "session", element);
            } else if factory.name() == "rtpjitterbuffer" {
                jitterbuffer_in.watch_static(epoch, element, "sink");
                jitterbuffer_out.watch_static(epoch, element, "src");
                jitterbuffers.add(element);
            } else if let Some(link) = behind_jitterbuffer(&factory.name()) {
                after_jitterbuffer.watch_element(epoch, link, element);
            } else if let Some(&link) = CHAIN.iter().find(|&&f| factory.name() == f) {
                if (link == "capsfilter" || link == "queue") && !beside_nicesrc(element) {
                    return;
                }
                chain.watch_element(epoch, link, element);
                if link == "queue" {
                    queues.add(element);
                }
            }
        });

        // Strom connected its `pad-added` handler to `whipserversrc` when it
        // built the session, so the test's runs after Strom's has returned.
        for element in session.children() {
            let factory = element.factory().map(|f| f.name());
            if factory.as_deref() == Some("whipserversrc") {
                self.pads.watch_element(epoch, &element);
                self.session_whipserversrcs.add(&element);
                self.watch_source_pads("whipserversrc", &element);
            }
        }

        for element in session.iterate_recurse().into_iter().flatten() {
            if !element.factory().is_some_and(|f| f.name() == "webrtcbin") {
                continue;
            }
            self.session_webrtcbins.add(&element);
            self.timeline.watch_webrtcbin(epoch, "session", &element);
            self.pads.watch_webrtcbin(epoch, &element);
            let webrtcbin = self.webrtcbin.clone();
            element.connect_pad_added(move |_, pad| {
                if pad.direction() == gst::PadDirection::Src {
                    webrtcbin.watch(epoch, pad);
                }
            });
            for pad in element.src_pads() {
                self.webrtcbin.watch(epoch, &pad);
            }
            // A webrtcbin with no src pad yet is watched from the first one.
            self.webrtcbin.attached.store(true, Ordering::Relaxed);
            self.watch_source_pads("webrtcbin", &element);
        }
    }

    /// Count at each source pad of `element` on its own, those it has and those
    /// it gets.
    fn watch_source_pads(&self, factory: &'static str, element: &gst::Element) {
        let epoch = self.epoch;
        let source_pads = self.source_pads.clone();
        element.connect_pad_added(move |element, pad| {
            if pad.direction() == gst::PadDirection::Src {
                // Buffer probe: to tell a pad that still flows from one that
                // stopped.
                source_pads.watch_pad(epoch, factory, element, pad);
            }
        });
        for pad in element.src_pads() {
            self.source_pads.watch_pad(epoch, factory, element, &pad);
        }
    }

    /// The state of each source pad of the session's `webrtcbin` and
    /// `whipserversrc` and of the pad it is linked to, and what that says of
    /// `webrtcbin`'s `src_1`.
    fn source_pad_report(&self) -> String {
        let now = self.epoch.elapsed().as_millis() as u64;
        let mut report = String::from("  source pads of the session:\n");
        let mut src_1 = Vec::new();
        for (factory, elements) in [
            ("webrtcbin", &self.session_webrtcbins),
            ("whipserversrc", &self.session_whipserversrcs),
        ] {
            let elements = elements.live();
            if elements.is_empty() {
                let _ = writeln!(report, "    {factory}: none found");
            }
            for element in elements {
                let mut pads = element.src_pads();
                pads.sort_by_key(|pad| pad.name());
                for pad in pads {
                    let stage = self.source_pads.stage_of(&pad);
                    let last_ms = stage
                        .as_ref()
                        .filter(|stage| stage.buffers.load(Ordering::Relaxed) > 0)
                        .map(|stage| stage.last_ms.load(Ordering::Relaxed));
                    // Read before the verdict, which may add a probe.
                    let state = pad_state(&pad);
                    let verdict = pad_verdict(&pad, last_ms, now);
                    let _ = writeln!(report, "    {factory} {}: {verdict}", pad.name());
                    let _ = writeln!(report, "      {state}");
                    let count = stage.map_or_else(
                        || "not counted, no probe was attached".to_string(),
                        |stage| stage.line(),
                    );
                    let _ = writeln!(report, "      {count}");
                    let _ = match pad.peer() {
                        Some(peer) => writeln!(
                            report,
                            "      peer {}: {}",
                            peer.path_string(),
                            pad_state(&peer)
                        ),
                        None => writeln!(report, "      peer: none"),
                    };
                    if factory == "webrtcbin" && pad.name() == "src_1" {
                        src_1.push(verdict);
                    }
                }
            }
        }
        if src_1.is_empty() {
            report.push_str("  webrtcbin src_1: no such pad\n");
        }
        for verdict in src_1 {
            let _ = writeln!(report, "  webrtcbin src_1: {verdict}");
        }
        report
    }

    /// The line every cycle prints, to compare those that pass with those that
    /// fail.
    fn cycle_line(&self) -> String {
        let red = self
            .after_jitterbuffer
            .count_at("rtpptdemux", "src_96")
            .map_or_else(
                || "no such pad".to_string(),
                |(packets, payload)| format!("{packets} packet(s){payload}"),
            );
        let pads = self.source_pads.names();
        let last = match self.webrtcbin.buffers.load(Ordering::Relaxed) {
            0 => "none".to_string(),
            _ => format!("at {} ms", self.webrtcbin.last_ms.load(Ordering::Relaxed)),
        };
        format!(
            "RED count, rtpptdemux src_96: {red}; source pads that appeared: {}; \
             last packet out of webrtcbin: {last}",
            pads.join(", ")
        )
    }

    /// Remove every probe and signal handler, before the pipelines they are on
    /// are stopped.
    fn unwatch(&self) {
        for stage in self.all() {
            stage.unwatch();
        }
        self.source_pads.unwatch();
        self.chain.unwatch();
        self.after_jitterbuffer.unwatch();
        self.pads.unwatch();
        self.timeline.unwatch();
    }

    /// The connection states of both `webrtcbin`s, the levels of the session's
    /// queue behind `nicesrc` and the statistics of its jitterbuffer, one line
    /// each.
    fn properties(&self) -> String {
        let mut lines = String::new();
        for (side, webrtcbins) in [
            ("publisher", &self.publisher_webrtcbins),
            ("session", &self.session_webrtcbins),
        ] {
            let webrtcbins = webrtcbins.live();
            if webrtcbins.is_empty() {
                let _ = writeln!(lines, "  {side} webrtcbin: none found");
            }
            for webrtcbin in webrtcbins {
                let _ = writeln!(
                    lines,
                    "  {side} webrtcbin: ice-connection-state {}, connection-state {}",
                    property_text(&webrtcbin, "ice-connection-state"),
                    property_text(&webrtcbin, "connection-state")
                );
            }
        }
        let queues = self.session_queues.live();
        if queues.is_empty() {
            lines.push_str("  session queue behind nicesrc: none found\n");
        }
        for queue in queues {
            let _ = writeln!(
                lines,
                "  session {}: current-level-buffers {}, current-level-bytes {}, \
                 current-level-time {}",
                queue.name(),
                property_text(&queue, "current-level-buffers"),
                property_text(&queue, "current-level-bytes"),
                property_text(&queue, "current-level-time")
            );
        }
        let jitterbuffers = self.session_jitterbuffers.live();
        if jitterbuffers.is_empty() {
            lines.push_str("  session rtpjitterbuffer: none found\n");
        }
        for jitterbuffer in jitterbuffers {
            let name = jitterbuffer.name();
            let stats = jitterbuffer.find_property("stats").and_then(|_| {
                let value = jitterbuffer.property_value("stats");
                value.get::<gst::Structure>().ok()
            });
            let _ = match stats {
                Some(stats) => writeln!(lines, "  session {name}: {stats:?}"),
                None => writeln!(lines, "  session {name}: stats absent"),
            };
        }
        lines
    }

    /// The `get-stats` of both `webrtcbin`s, and the ports of their selected
    /// local candidates.
    fn webrtc_stats(&self) -> (String, Vec<(&'static str, u32)>) {
        let mut lines = String::new();
        let mut ports = Vec::new();
        for (side, webrtcbins) in [
            ("publisher", &self.publisher_webrtcbins),
            ("session", &self.session_webrtcbins),
        ] {
            for webrtcbin in webrtcbins.live() {
                lines.push_str(&webrtc_stats(side, &webrtcbin, &mut ports));
            }
        }
        (lines, ports)
    }

    /// The stages that counted nothing, and the ICE events never noted.
    fn silent(&self) -> Vec<String> {
        let mut silent: Vec<String> = self
            .all()
            .into_iter()
            .filter(|stage| stage.buffers.load(Ordering::Relaxed) == 0)
            .map(|stage| stage.name.clone())
            .collect();
        for factory in ["webrtcbin", "whipserversrc"] {
            if !self.source_pads.counted_any(factory) {
                silent.push(format!("session: a {factory} source pad"));
            }
        }
        let demuxed = self.after_jitterbuffer.count_at("rtpptdemux", "sink");
        if demuxed.map_or(0, |(packets, _)| packets) == 0 {
            silent.push("session: rtpptdemux sink".to_string());
        }
        silent.extend(self.chain.silent());
        silent.extend(self.timeline.silent().into_iter().map(String::from));
        silent
    }
}

/// Note when the WHIP Input says a session ended, and why.
fn note_ended_sessions(events: &mut Receiver<StromEvent>, epoch: Instant, ended: &mut Vec<String>) {
    loop {
        match events.try_recv() {
            Ok(StromEvent::WhipSessionEnded {
                session_id, reason, ..
            }) => ended.push(format!(
                "session {session_id}: {reason:?}, seen at {} ms",
                epoch.elapsed().as_millis()
            )),
            Ok(_) => {}
            Err(TryRecvError::Lagged(missed)) => ended.push(format!("{missed} event(s) missed")),
            Err(_) => break,
        }
    }
}

/// Where the cycle's media stopped, and what was still there when it did.
fn stall_report(tap: &Tap, stages: &Stages, publisher: &gst::Pipeline, ended: &[String]) -> String {
    // Read before anything below asks GStreamer for something; printed last.
    let nicesrcs: Vec<String> = stages
        .session_nicesrcs
        .live()
        .iter()
        .map(|nicesrc| nicesrc.name().to_string())
        .collect();
    let threads = thread_report(&nicesrcs);
    let mut report = format!(
        "stages, {} ms into the cycle:\n",
        stages.epoch.elapsed().as_millis()
    );
    for stage in stages.all() {
        let _ = writeln!(report, "  {}", stage.line());
        if Arc::ptr_eq(stage, &stages.wire_in) {
            for line in stages.chain.lines() {
                let _ = writeln!(report, "    {line}");
            }
        }
        if Arc::ptr_eq(stage, &stages.jitterbuffer_out) {
            let lines = stages.after_jitterbuffer.lines();
            if lines.is_empty() {
                report.push_str("    behind the jitterbuffer: no element found\n");
            }
            for line in lines {
                let _ = writeln!(report, "    {line}");
            }
        }
    }
    report.push_str(
        "  reading the receive chain (indented): the first element that takes more \
         than its source pads give out together is where the push stops\n",
    );
    report.push_str(&stages.source_pad_report());
    report.push_str(&stages.properties());
    report.push_str(&stages.pads.report());
    report.push_str(&stages.timeline.report());
    let (stats, ports) = stages.webrtc_stats();
    report.push_str(&stats);
    // Read now, right after the stats that name the ports; printed last.
    let udp = udp_report(&ports, stages.udp_at_start.as_ref());
    let _ = writeln!(
        report,
        "  publisher pipeline: {:?}, pending {:?}",
        publisher.current_state(),
        publisher.pending_state()
    );

    let manager = tap.app.whip_session_manager();
    match manager.get_endpoint_config(&tap.endpoint_id) {
        Some(config) => {
            match config.pipeline_weak.upgrade() {
                Some(flow) => {
                    let _ = writeln!(
                        report,
                        "  flow pipeline: {:?}, pending {:?}",
                        flow.current_state(),
                        flow.pending_state()
                    );
                }
                None => report.push_str("  flow pipeline: gone\n"),
            }
            if let Some(appsrc) = config.slot_video_appsrcs.first() {
                let _ = writeln!(
                    report,
                    "  slot appsrc: {} buffer(s) queued",
                    appsrc.current_level_buffers()
                );
            }
            for decodebin in config.slot_decodebins.iter().flatten() {
                if let Some(decodebin) = decodebin.element.upgrade() {
                    let _ = writeln!(
                        report,
                        "  slot decodebin: {:?}, pending {:?}",
                        decodebin.current_state(),
                        decodebin.pending_state()
                    );
                }
            }
        }
        None => report.push_str("  endpoint: not registered\n"),
    }

    let sessions = manager.sessions_for_endpoint(&tap.endpoint_id);
    if sessions.is_empty() {
        report.push_str("  live sessions: none\n");
    }
    for session in sessions {
        let _ = writeln!(
            report,
            "  live session {} on slot {}: {:?}, pending {:?}",
            session.resource_id,
            session.slot,
            session.pipeline.current_state(),
            session.pipeline.pending_state()
        );
    }
    if ended.is_empty() {
        report.push_str("  ended sessions: none\n");
    }
    for line in ended {
        let _ = writeln!(report, "  ended {line}");
    }
    report.push_str(&udp);
    report.push_str(&threads);
    report
}

/// What the middleware and the cycles share.
struct Tap {
    app: AppState,
    endpoint_id: String,
    /// Every offer posted to the endpoint, with its answer.
    seen: Mutex<Vec<Exchange>>,
    /// The running cycle's counters.
    stages: Mutex<Option<Arc<Stages>>>,
}

/// `offer` with VP8 added to its video section, as the preferred codec.
fn add_vp8(offer: &str) -> String {
    let mut lines: Vec<String> = offer.lines().map(str::to_string).collect();
    let video = lines
        .iter()
        .position(|line| line.starts_with("m=video "))
        .expect("the offer has video");
    let end = lines[video + 1..]
        .iter()
        .position(|line| line.starts_with("m="))
        .map_or(lines.len(), |index| video + 1 + index);
    let payload = (96..=127)
        .find(|pt| !offer.contains(&format!("a=rtpmap:{pt} ")))
        .expect("a free payload type");
    lines.insert(end, format!("a=rtpmap:{payload} VP8/90000"));
    // "m=video <port> <proto> <payload type> ..."
    let mut media: Vec<String> = lines[video].split(' ').map(str::to_string).collect();
    media.insert(3, payload.to_string());
    lines[video] = media.join(" ");
    lines.join("\r\n") + "\r\n"
}

/// Add VP8 to every offer on its way to the endpoint, and record the exchange.
/// A session the offer made is watched before its answer goes back.
async fn offer_vp8_too(tap: Arc<Tap>, request: Request<Body>, next: Next) -> Response {
    if request.method() != Method::POST || !request.uri().path().starts_with("/whip/") {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("request body");
    let offer = add_vp8(&String::from_utf8_lossy(&body));
    parts.headers.remove(header::CONTENT_LENGTH);
    let response = next
        .run(Request::from_parts(parts, Body::from(offer.clone())))
        .await;

    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("response body");
    if parts.status == StatusCode::CREATED {
        let stages = tap.stages.lock().unwrap().clone();
        if let Some(stages) = stages {
            let manager = tap.app.whip_session_manager();
            for session in manager.sessions_for_endpoint(&tap.endpoint_id) {
                stages.watch_session(&session.pipeline);
            }
        }
    }
    tap.seen.lock().unwrap().push(Exchange {
        offer,
        status: parts.status,
        answer: String::from_utf8_lossy(&body).into_owned(),
    });
    Response::from_parts(parts, Body::from(body))
}

/// Await `future`, or fail naming it.
pub(crate) async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish within 30 s"))
}

/// A WHIP publisher: H.264 from a test source into `whipclientsink`.
fn start_publisher(url: &str, stages: &Stages) -> gst::Pipeline {
    let publisher = gst::parse::launch(
        "videotestsrc is-live=true ! video/x-raw,format=I420,width=320,height=240,framerate=30/1 \
         ! x264enc name=enc tune=zerolatency key-int-max=15 bframes=0 speed-preset=ultrafast \
         ! h264parse name=parse ! whipclientsink name=pub",
    )
    .expect("publisher pipeline")
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = publisher.by_name("pub").unwrap();
    sink.set_property("stun-server", None::<&str>);
    sink.property::<gst::glib::Object>("signaller")
        .set_property("whip-endpoint", url);
    stages.watch_publisher(&sink);
    let encoder = publisher.by_name("enc").unwrap();
    stages.encoded.watch_static(stages.epoch, &encoder, "src");
    let parser = publisher.by_name("parse").unwrap();
    stages
        .publisher_sink
        .watch_static(stages.epoch, &parser, "src");
    publisher
        .set_state(gst::State::Playing)
        .expect("publisher plays");
    publisher
}

/// [`whip_flow`] with decoding on and its video going into a `fakesink`.
pub(crate) fn decoding_flow(endpoint_id: &str) -> Flow {
    let mut flow = whip_flow(endpoint_id);
    flow.blocks[0]
        .properties
        .insert("decode".to_string(), PropertyValue::Bool(true));
    flow.elements.push(Element {
        id: "sink".to_string(),
        element_type: "fakesink".to_string(),
        properties: [
            ("async".to_string(), PropertyValue::Bool(false)),
            ("signal-handoffs".to_string(), PropertyValue::Bool(true)),
        ]
        .into_iter()
        .collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    });
    flow.links.push(Link {
        from: format!("{BLOCK_ID}:video_out"),
        to: "sink:sink".to_string(),
    });
    flow
}

/// Start the flow, publish to it until decoded video leaves the block, and take
/// both down again.
async fn publish_once(
    state: &common::state::TestState,
    flow_id: FlowId,
    endpoint_id: &str,
    url: String,
    tap: &Tap,
    progress: &Progress,
    cycle: usize,
) {
    let stages = Arc::new(Stages::new());
    *tap.stages.lock().unwrap() = Some(stages.clone());
    let mut events = state.events().subscribe();
    let mut ended = Vec::new();

    progress.at(format!("cycle {cycle}: start_flow"));
    within("start_flow", state.start_flow(&flow_id))
        .await
        .expect("start_flow failed");

    let frames = Arc::new(AtomicUsize::new(0));
    // The references into the flow are dropped before it stops.
    let sink = {
        let config = state
            .whip_session_manager()
            .get_endpoint_config(endpoint_id)
            .expect("start_flow registers the endpoint");
        let pipeline = config.pipeline_weak.upgrade().expect("the flow pipeline");
        let appsrc = config.slot_video_appsrcs.first().expect("slot appsrc");
        let decodebin = config
            .slot_decodebins
            .first()
            .and_then(|slot| slot.first())
            .and_then(|decodebin| decodebin.element.upgrade())
            .expect("the slot's video decodebin");
        stages.watch_slot(appsrc.upcast_ref(), &decodebin);
        pipeline.by_name("sink").expect("the flow's sink")
    };
    let counter = frames.clone();
    let flow_sink = stages.flow_sink.clone();
    let epoch = stages.epoch;
    stages.flow_sink.attached.store(true, Ordering::Relaxed);
    sink.connect("handoff", false, move |_| {
        counter.fetch_add(1, Ordering::Relaxed);
        flow_sink.hit(epoch, 1);
        None
    });

    progress.at(format!("cycle {cycle}: publisher start"));
    let publisher_stages = stages.clone();
    let publisher = within(
        "publisher start",
        tokio::task::spawn_blocking(move || start_publisher(&url, &publisher_stages)),
    )
    .await
    .expect("publisher start panicked");

    progress.at(format!("cycle {cycle}: waiting for decoded video"));
    let deadline = Instant::now() + Duration::from_secs(30);
    while frames.load(Ordering::Relaxed) < FRAMES && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        note_ended_sessions(&mut events, stages.epoch, &mut ended);
    }

    {
        let seen = tap.seen.lock().unwrap();
        let exchange = seen
            .last()
            .unwrap_or_else(|| panic!("cycle {cycle}: the publisher sent no offer"));
        assert!(
            exchange.offer.contains("VP8/90000") && exchange.offer.contains("H264/90000"),
            "cycle {cycle}: not a VP8 + H.264 offer: {}",
            exchange.offer
        );
        assert_eq!(
            exchange.status,
            StatusCode::CREATED,
            "cycle {cycle}: {}",
            exchange.answer
        );
        assert!(
            exchange.answer.contains("H264/90000") && !exchange.answer.contains("VP8/90000"),
            "cycle {cycle}: not answered with H.264 alone: {}",
            exchange.answer
        );
    }
    let decoded = frames.load(Ordering::Relaxed);
    let outcome = if decoded < FRAMES {
        "short of frames"
    } else {
        "got its frames"
    };
    // Not `eprintln!`: libtest would hide the line of a passing test.
    let _ = writeln!(
        std::io::stderr(),
        "cycle {cycle}: {outcome}, {decoded} decoded; {}",
        stages.cycle_line()
    );
    if decoded < FRAMES {
        note_ended_sessions(&mut events, stages.epoch, &mut ended);
        let report = stall_report(tap, &stages, &publisher, &ended);
        let failure = format!(
            "cycle {cycle}: {decoded} decoded frame(s) left the WHIP Input in 30 s, \
             wanted {FRAMES}\n{report}"
        );
        let _ = writeln!(std::io::stderr(), "{failure}");
        panic!("{failure}");
    }
    // A probe that stopped matching would name the wrong stage in a failure.
    let silent = stages.silent();
    assert!(
        silent.is_empty(),
        "cycle {cycle}: video got through, but nothing was counted at {silent:?}\n{}",
        stall_report(tap, &stages, &publisher, &ended)
    );
    let caps = sink
        .static_pad("sink")
        .and_then(|pad| pad.current_caps())
        .expect("the sink negotiated");
    assert!(
        caps.structure(0).is_some_and(|s| s.has_name("video/x-raw")),
        "cycle {cycle}: not decoded video: {caps}"
    );
    drop(sink);
    stages.unwatch();

    progress.at(format!("cycle {cycle}: publisher stop"));
    within(
        "publisher stop",
        tokio::task::spawn_blocking(move || publisher.set_state(gst::State::Null)),
    )
    .await
    .expect("publisher stop panicked")
    .expect("publisher stops");

    progress.at(format!("cycle {cycle}: stop_flow"));
    within("stop_flow", state.stop_flow(&flow_id))
        .await
        .expect("stop_flow failed");
}

#[test]
fn an_offer_with_vp8_and_h264_gives_decoded_video() {
    gst::init().expect("gstreamer init");
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) || !common::plugins_available(REQUIRED_FOR_MEDIA) {
        return;
    }
    // The cycles take far longer than `run_bounded` allows one scenario.
    run_within(Duration::from_secs(600), |progress| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        runtime.block_on(async {
            let endpoint_id = "codec-mixed";
            let state = common::state::new();
            let flow = decoding_flow(endpoint_id);
            let flow_id = flow.id;
            state.upsert_flow(flow).await.expect("upsert_flow failed");

            let tap = Arc::new(Tap {
                app: state.app(),
                endpoint_id: endpoint_id.to_string(),
                seen: Mutex::new(Vec::new()),
                stages: Mutex::new(None),
            });
            let recorder = tap.clone();
            let router: Router = strom::create_app_with_state(state.app()).await;
            let app = router.layer(middleware::from_fn(
                move |request: Request<Body>, next: Next| {
                    offer_vp8_too(recorder.clone(), request, next)
                },
            ));
            let port = common::listener_port();
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .expect("listen");
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let url = format!("http://127.0.0.1:{port}/whip/{endpoint_id}");

            for cycle in 0..CYCLES {
                publish_once(
                    &state,
                    flow_id,
                    endpoint_id,
                    url.clone(),
                    &tap,
                    progress,
                    cycle,
                )
                .await;
            }
        });
    });
}
