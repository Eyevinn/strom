//! A WHEP viewer must get pre-encoded H.264 whatever profile and level its
//! offer names.
//!
//! Browsers offer H.264 Baseline first, and the WHEP Output block answers with
//! that payload type whatever profile the encoder produces. webrtcsink puts the
//! offered profile and level on the capsfilter in front of the viewer's
//! payloader, where a High profile stream, or one above the offered level 3.1,
//! fails with `not-negotiated` at its first keyframe unless the block strips
//! them.
//!
//! webrtcsink sets a viewer's streams up in `HashMap` order, so the strip has
//! to hold when the video stream is set up first. A video-only offer makes that
//! the only order.
//!
//! The test builds the real block, feeds it High profile H.264, POSTs a
//! Chrome-shaped video-only offer to the block's internal WHEP endpoint and
//! waits for the viewer's payloader to emit a buffer. No ICE or DTLS is needed:
//! the chain negotiates as soon as the first keyframe reaches the session.
//!
//! The same harness checks that VP8 from the Video Encoder block reaches a
//! viewer that offers only VP8. The block leaves VP8 out of what it offers
//! for raw input, so this guards that encoded VP8 still gets through.

use crate::common;

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use strom::blocks::builtin::get_builder;
use strom::blocks::BlockBuildContext;
use strom::events::EventBroadcaster;
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_webrtc::{WebRTCICEConnectionState, WebRTCPeerConnectionState};

/// `x264enc` is in plugins-ugly, `nicesrc` in gstreamer1.0-nice; CI installs
/// both.
const REQUIRED: &[&str] = &[
    "videotestsrc",
    "x264enc",
    "h264parse",
    "rtph264pay",
    "capsfilter",
    "webrtcbin",
    "nicesrc",
    "dtlssrtpenc",
    "whepserversink",
];

const INSTANCE: &str = "whep_out";

/// Skipping on a missing element passes green and guards nothing, so CI sets
/// `STROM_REQUIRE_GST_PLUGINS=1` to turn a skip into a failure.
fn plugins_available() -> bool {
    init_gst();
    let missing: Vec<&str> = REQUIRED
        .iter()
        .copied()
        .filter(|e| gst::ElementFactory::find(e).is_none())
        .collect();
    if missing.is_empty() {
        return true;
    }
    assert!(
        strom_types::env::var_opt("STROM_REQUIRE_GST_PLUGINS").is_none(),
        "STROM_REQUIRE_GST_PLUGINS is set but these elements are missing: {}",
        missing.join(", ")
    );
    eprintln!(
        "skipping: missing GStreamer elements: {}",
        missing.join(", ")
    );
    false
}

/// The WHIP/WHEP elements come from `gst-plugins-rs`, which is linked into the
/// binary and registered at startup. A test binary has to register it itself.
fn init_gst() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        common::init_static_plugins();
        strom::gpu::detect_gpu_capabilities();
    });
}

/// A video-only offer shaped like Chrome's: H.264 Baseline 3.1 as the only
/// payload type, which is also the first H.264 entry in a real Chrome offer.
/// The ICE and DTLS values are syntactically valid and never used.
const OFFER: &str = "v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
a=extmap-allow-mixed\r\n\
a=msid-semantic: WMS\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 102\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=ice-ufrag:abcd\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 7B:8B:F0:65:5F:78:E2:51:3B:AC:6F:F3:3F:46:1B:35:DC:B8:5F:64:1A:24:C2:43:F0:A1:58:D0:A1:2C:19:08\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtcp-rsize\r\n\
a=rtpmap:102 H264/90000\r\n\
a=rtcp-fb:102 goog-remb\r\n\
a=rtcp-fb:102 transport-cc\r\n\
a=rtcp-fb:102 ccm fir\r\n\
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n";

/// A video-only offer with VP8 as the only payload type, as a receiver that
/// decodes nothing newer sends.
const VP8_OFFER: &str = "v=0\r\n\
o=- 4611731400430051337 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
a=msid-semantic: WMS\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=ice-ufrag:abcd\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 7B:8B:F0:65:5F:78:E2:51:3B:AC:6F:F3:3F:46:1B:35:DC:B8:5F:64:1A:24:C2:43:F0:A1:58:D0:A1:2C:19:08\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtcp-rsize\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtcp-fb:96 goog-remb\r\n\
a=rtcp-fb:96 transport-cc\r\n\
a=rtcp-fb:96 ccm fir\r\n\
a=rtcp-fb:96 nack\r\n\
a=rtcp-fb:96 nack pli\r\n";

/// A video-only offer shaped like a browser's: H.264, VP9, AV1 and VP8, in
/// that order of preference.
const BROWSER_OFFER: &str = "v=0\r\n\
o=- 4611731400430051338 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
a=msid-semantic: WMS\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 102 98 45 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=ice-ufrag:abcd\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 7B:8B:F0:65:5F:78:E2:51:3B:AC:6F:F3:3F:46:1B:35:DC:B8:5F:64:1A:24:C2:43:F0:A1:58:D0:A1:2C:19:08\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtcp-rsize\r\n\
a=rtpmap:102 H264/90000\r\n\
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:98 VP9/90000\r\n\
a=rtcp-fb:98 nack\r\n\
a=rtcp-fb:98 nack pli\r\n\
a=fmtp:98 profile-id=0\r\n\
a=rtpmap:45 AV1/90000\r\n\
a=rtcp-fb:45 nack\r\n\
a=rtcp-fb:45 nack pli\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtcp-fb:96 nack\r\n\
a=rtcp-fb:96 nack pli\r\n";

/// What came back from the block's WHEP endpoint, or what went wrong asking.
/// The helper used to return the first line of the response and turn every
/// failure into `""`, so a read timeout and a connection closed with no
/// reply looked the same (#1548).
#[derive(Debug)]
enum OfferOutcome {
    /// The sink's HTTP server never accepted a connection.
    ConnectFailed(String),
    /// The request could not be sent.
    SendFailed(String),
    /// Nothing was read before the read timeout.
    ReadTimeout(Duration),
    /// The server closed the connection without a byte.
    ClosedWithNoBytes,
    /// A read failed with no bytes read, and it was not a timeout.
    ReadFailed(String),
    /// A response arrived: its status line and the start of its body.
    Response { status: String, body_start: String },
}

impl OfferOutcome {
    /// `Ok` only for a 201 answer.
    fn check(&self) -> Result<(), String> {
        match self {
            OfferOutcome::Response { status, .. } if status.contains(" 201 ") => Ok(()),
            OfferOutcome::Response { status, body_start } => Err(format!(
                "offer not accepted: status line {:?}, body starts {:?}",
                status, body_start
            )),
            OfferOutcome::ConnectFailed(e) => {
                Err(format!("offer not sent: could not connect: {}", e))
            }
            OfferOutcome::SendFailed(e) => Err(format!("offer not sent: write failed: {}", e)),
            OfferOutcome::ReadTimeout(limit) => Err(format!(
                "offer not answered: no byte read within the {:?} read timeout",
                limit
            )),
            OfferOutcome::ClosedWithNoBytes => {
                Err("offer not answered: the server closed the connection with no reply".into())
            }
            OfferOutcome::ReadFailed(e) => Err(format!("offer not answered: read failed: {}", e)),
        }
    }
}

/// How long `post_offer` waits for the sink's HTTP server to accept, and how
/// long it waits for a reply after that.
///
/// webrtcsink starts that server only when codec discovery is done, and for
/// raw video discovery runs every encoder at the input's size
/// (`docs/UPSTREAM_NOTES.md`). On the Windows runner the 1080p test took 6.6 s
/// and 9.3 s in the two runs where it passed, and in eight runs nothing was
/// listening after 10 s (#1789).
const CONNECT_WAIT: Duration = if cfg!(target_os = "windows") {
    Duration::from_secs(60)
} else {
    Duration::from_secs(10)
};
const REPLY_WAIT: Duration = Duration::from_secs(10);

/// POST `offer` to the block's internal WHEP endpoint. Retries the connect
/// until the sink's HTTP server is listening, then says what happened.
fn post_offer(port: u16, offer: &str) -> OfferOutcome {
    let started = Instant::now();
    let deadline = started + CONNECT_WAIT;
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                return OfferOutcome::ConnectFailed(format!(
                    "WHEP endpoint on port {} never listened within {:?}: {}",
                    port, CONNECT_WAIT, e
                ))
            }
        }
    };
    // Written past libtest's capture, so that a passing run shows how close
    // it came to CONNECT_WAIT.
    let _ = writeln!(
        std::io::stderr(),
        "WHEP endpoint on port {} accepted after {:.3?} (limit {:?})",
        port,
        started.elapsed(),
        CONNECT_WAIT
    );
    stream
        .set_read_timeout(Some(REPLY_WAIT))
        .expect("read timeout");
    let request = format!(
        "POST /whep/endpoint HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/sdp\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        port,
        offer.len(),
        offer
    );
    if let Err(e) = stream.write_all(request.as_bytes()) {
        return OfferOutcome::SendFailed(e.to_string());
    }
    let mut bytes = Vec::new();
    let read = stream.read_to_end(&mut bytes);
    if bytes.is_empty() {
        return match read {
            Ok(_) => OfferOutcome::ClosedWithNoBytes,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                OfferOutcome::ReadTimeout(REPLY_WAIT)
            }
            Err(e) => OfferOutcome::ReadFailed(e.to_string()),
        };
    }
    // A reply that was cut short still carries its status line.
    let response = String::from_utf8_lossy(&bytes);
    let status = response.lines().next().unwrap_or_default().to_string();
    let body_start: String = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect();
    OfferOutcome::Response { status, body_start }
}

/// What one viewer got from the block.
struct Viewer {
    /// Buffers the viewer's payloader pushed.
    payloaded: usize,
    /// The level the viewer's payloader was given.
    level: Option<String>,
    /// The media type the viewer's payloader was given.
    media_type: Option<String>,
    /// The sink's `video-caps` once the input's caps arrived: what it may
    /// offer viewers.
    video_caps: String,
    /// `Err` with what happened if the offer did not get a 201 answer. Check
    /// it before the media assertions: nothing else can be right then.
    offer: Result<(), String>,
    /// Anything that went wrong along the way, with times in seconds from the
    /// start of the helper.
    problems: Vec<String>,
}

impl Viewer {
    /// Fail on the offer first, with what the helper saw.
    fn assert_offer_accepted(&self) {
        if let Err(e) = &self.offer {
            panic!("{} ({:?})", e, self.problems);
        }
    }
}

/// How long a viewer may take to get its first payloaded buffer. Returns as
/// soon as one arrives, so only a failing run waits this long. It ends before
/// the block's 30 s `CONNECT_TIMEOUT`, at which the unconnected-viewer reaper
/// ends the session: no peer ever connects here. A failing run can then still
/// read the session's payloader (#1890).
const PAYLOAD_WAIT: Duration = Duration::from_secs(28);

/// Buffers seen at one point in front of the viewer's payloader. Atomics only:
/// the probe that fills it runs per buffer.
struct BufferCount {
    buffers: AtomicUsize,
    keyframes: AtomicUsize,
    discont: AtomicUsize,
    /// When the first buffer passed, in ns since the helper's start;
    /// `u64::MAX` until then.
    first_ns: AtomicU64,
}

impl BufferCount {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            buffers: AtomicUsize::new(0),
            keyframes: AtomicUsize::new(0),
            discont: AtomicUsize::new(0),
            first_ns: AtomicU64::new(u64::MAX),
        })
    }

    /// Count the buffers that pass `pad`.
    fn watch(self: &Arc<Self>, pad: &gst::Pad, t0: Instant) {
        let count = self.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_ref() {
                let flags = buffer.flags();
                count.buffers.fetch_add(1, Ordering::Relaxed);
                if !flags.contains(gst::BufferFlags::DELTA_UNIT) {
                    count.keyframes.fetch_add(1, Ordering::Relaxed);
                }
                if flags.contains(gst::BufferFlags::DISCONT) {
                    count.discont.fetch_add(1, Ordering::Relaxed);
                }
                if count.first_ns.load(Ordering::Relaxed) == u64::MAX {
                    let now = t0.elapsed().as_nanos() as u64;
                    count.first_ns.store(now, Ordering::Relaxed);
                }
            }
            gst::PadProbeReturn::Ok
        });
    }

    fn describe(&self) -> String {
        let first = match self.first_ns.load(Ordering::Relaxed) {
            u64::MAX => "never".to_string(),
            ns => format!("+{:.3?}", Duration::from_nanos(ns)),
        };
        format!(
            "{} buffers ({} keyframes, {} with DISCONT), first at {}",
            self.buffers.load(Ordering::Relaxed),
            self.keyframes.load(Ordering::Relaxed),
            self.discont.load(Ordering::Relaxed),
            first
        )
    }
}

/// The payloader's caps and its session pipeline's state, for a failing run.
fn describe_payloader(payloader: Option<gst::Element>) -> String {
    let Some(payloader) = payloader else {
        return "no viewer payloader left to read (none created, or its session \
                pipeline is gone)"
            .to_string();
    };
    let caps = |pad: &str| {
        payloader
            .static_pad(pad)
            .and_then(|pad| pad.current_caps())
            .map(|caps| caps.to_string())
    };
    let pipeline = payloader
        .parent()
        .and_then(|parent| parent.downcast::<gst::Pipeline>().ok());
    let state = match pipeline {
        Some(pipeline) => {
            let (_, current, pending) = pipeline.state(gst::ClockTime::ZERO);
            format!(
                "{} state {:?} pending {:?}",
                pipeline.name(),
                current,
                pending
            )
        }
        None => "none".to_string(),
    };
    format!(
        "payloader {}: sink caps {:?}, src caps {:?}, session pipeline: {}",
        payloader.name(),
        caps("sink"),
        caps("src"),
        state
    )
}

/// The error and warning lines GStreamer's `webrtcsink*` and `webrtcbin*`
/// categories have logged in this process, the last [`WEBRTC_LOG_LINES`] of
/// them, collected by [`collect_webrtc_log`].
static WEBRTC_LOG: Mutex<VecDeque<(Instant, String)>> = Mutex::new(VecDeque::new());

const WEBRTC_LOG_LINES: usize = 200;

/// Start collecting them, once per process. webrtcsink drops what its session
/// pipeline posts on the bus, so why it ended a session is only in its log
/// (#1426).
fn collect_webrtc_log() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = gst::log::add_log_function(|category, level, _, _, _, object, message| {
            let name = category.name();
            if !matches!(level, gst::DebugLevel::Error | gst::DebugLevel::Warning)
                || !(name.starts_with("webrtcsink") || name.starts_with("webrtcbin"))
            {
                return;
            }
            let object = object.map(|o| o.to_string()).unwrap_or_default();
            if let (Some(text), Ok(mut lines)) = (message.get(), WEBRTC_LOG.lock()) {
                if lines.len() == WEBRTC_LOG_LINES {
                    lines.pop_front();
                }
                lines.push_back((
                    Instant::now(),
                    format!("{level:?} {name} {object}: {text}"),
                ));
            }
        });
        for name in ["webrtcsink*", "webrtcbin*"] {
            gst::log::set_threshold_for_name(name, gst::DebugLevel::Warning);
        }
    });
}

/// The collected lines logged since `t0`, each with its time from `t0`.
fn webrtc_log_since(t0: Instant) -> Vec<String> {
    let Ok(lines) = WEBRTC_LOG.lock() else {
        return Vec::new();
    };
    lines
        .iter()
        .filter_map(|(at, line)| {
            let since = at.checked_duration_since(t0)?;
            Some(format!("+{since:.3?} {line}"))
        })
        .collect()
}

/// A webrtcbin's `connection-state` or `ice-connection-state`, for a failing
/// run. It is read in a signal handler, so it must not panic.
fn peer_state(webrtcbin: &gst::Element, property: &str) -> String {
    if webrtcbin.find_property(property).is_none() {
        return "no such property".to_string();
    }
    let value = webrtcbin.property_value(property);
    if let Ok(state) = value.get::<WebRTCPeerConnectionState>() {
        return format!("{state:?}");
    }
    match value.get::<WebRTCICEConnectionState>() {
        Ok(state) => format!("{state:?}"),
        Err(e) => format!("unreadable: {e}"),
    }
}

/// Add the viewer's webrtcbin's connection states to `states`, now and at
/// each change, with times from `t0`. The handlers capture no GStreamer
/// object: each one reads the webrtcbin it is called with.
fn record_peer_states(webrtcbin: &gst::Element, states: &Arc<Mutex<Vec<String>>>, t0: Instant) {
    for property in ["connection-state", "ice-connection-state"] {
        let record = {
            let states = states.clone();
            move |webrtcbin: &gst::Element| {
                let line = format!(
                    "{} {} {} at +{:.3?}",
                    webrtcbin.name(),
                    property,
                    peer_state(webrtcbin, property),
                    t0.elapsed()
                );
                if let Ok(mut states) = states.lock() {
                    states.push(line);
                }
            }
        };
        record(webrtcbin);
        if webrtcbin.find_property(property).is_some() {
            webrtcbin.connect_notify(Some(property), move |webrtcbin, _| record(webrtcbin));
        }
    }
}

/// The log capture collects errors and warnings of the categories it names,
/// and nothing else. It shows nothing about webrtcsink itself.
#[test]
#[serial_test::serial(gl)]
fn webrtc_log_capture_keeps_only_webrtc_errors_and_warnings() {
    gst::init().expect("GStreamer initialises");
    collect_webrtc_log();
    let t0 = Instant::now();
    let category = |name: &str| {
        gst::DebugCategory::new(
            name,
            gst::DebugColorFlags::empty(),
            Some("log capture self-test"),
        )
    };
    // No threshold of their own: the capture has to raise it.
    let sink = category("webrtcsink-diag-selftest");
    let bin = category("webrtcbin-diag-selftest");
    gst::warning!(sink, "diag-selftest: sink warning");
    gst::error!(bin, "diag-selftest: bin error");
    // Let these reach the log function, so that it is what drops them.
    let other = category("diag-selftest-other");
    other.set_threshold(gst::DebugLevel::Warning);
    gst::warning!(other, "diag-selftest: other category");
    sink.set_threshold(gst::DebugLevel::Info);
    gst::info!(sink, "diag-selftest: sink info");

    let lines: Vec<String> = webrtc_log_since(t0)
        .into_iter()
        .filter(|line| line.contains("diag-selftest:"))
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("diag-selftest: sink warning"),
        "{lines:?}"
    );
    assert!(lines[1].contains("diag-selftest: bin error"), "{lines:?}");
}

/// What reaches the WHEP Output block's video input.
enum Input<'a> {
    /// Raw video; the block encodes it.
    Raw,
    /// H.264 of that profile from `x264enc`.
    H264(&'a str),
    /// VP8 from the real Video Encoder block.
    Vp8Block,
}

/// Build the WHEP Output block with one video track, feed it `width`x`height`
/// video at `fps`, and connect one video-only viewer. With `profile`, the
/// video arrives as H.264 of that profile; without, it arrives raw and the
/// block encodes it.
fn viewer_payloaded_buffers(profile: Option<&str>, width: i32, height: i32, fps: i32) -> Viewer {
    let input = profile.map_or(Input::Raw, Input::H264);
    viewer_payloaded(input, OFFER, width, height, fps)
}

/// [`viewer_payloaded_buffers`] with any input and offer.
fn viewer_payloaded(input: Input, offer: &str, width: i32, height: i32, fps: i32) -> Viewer {
    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    props.insert("num_audio_tracks".to_string(), PropertyValue::Int(0));
    props.insert("num_video_tracks".to_string(), PropertyValue::Int(1));
    props.insert(
        "endpoint_id".to_string(),
        PropertyValue::String("profile-filter-test".to_string()),
    );

    collect_webrtc_log();
    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let built = get_builder("builtin.whep_output")
        .expect("WHEP Output builder")
        .build(INSTANCE, &props, &ctx)
        .expect("WHEP Output builds");

    let pipeline = gst::Pipeline::new();
    let mut by_id: HashMap<String, gst::Element> = HashMap::new();
    for (id, element) in &built.elements {
        pipeline.add(element).expect("add block element");
        by_id.insert(id.clone(), element.clone());
    }
    for (from, to) in &built.internal_links {
        let src = &by_id[&from.element_id];
        let sink = &by_id[&to.element_id];
        match (&from.pad_name, &to.pad_name) {
            (Some(src_pad), Some(sink_pad)) => src
                .link_pads(Some(src_pad.as_str()), sink, Some(sink_pad.as_str()))
                .expect("internal pad link"),
            _ => src.link(sink).expect("internal element link"),
        }
    }

    let src = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .expect("videotestsrc");
    let raw = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("width", width)
                .field("height", height)
                .field("framerate", gst::Fraction::new(fps, 1))
                .build(),
        )
        .build()
        .expect("capsfilter");
    let mut chain = vec![src, raw];
    if let Input::Vp8Block = input {
        chain.push(common::block::videoenc_bin("vp8"));
    }
    if let Input::H264(profile) = input {
        let enc = gst::ElementFactory::make("x264enc")
            // No speed preset: `ultrafast` turns off the High profile tools and
            // x264 then labels the stream Constrained Baseline.
            .property_from_str("tune", "zerolatency")
            .property("key-int-max", 15u32)
            .build()
            .expect("x264enc");
        let encoded = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-h264")
                    .field("profile", profile)
                    .build(),
            )
            .build()
            .expect("capsfilter");
        let parse = gst::ElementFactory::make("h264parse")
            .build()
            .expect("h264parse");
        chain.extend([enc, encoded, parse]);
    }
    pipeline.add_many(&chain).expect("add source");
    chain.push(by_id[&format!("{}:video_queue", INSTANCE)].clone());
    gst::Element::link_many(&chain).expect("link source to block");

    let flow_id = strom_types::flow::FlowId::new_v4();
    let events = EventBroadcaster::with_capacity(16);
    for setup in ctx.take_element_setups() {
        setup(flow_id, events.clone());
    }
    let port = ctx
        .take_whep_endpoints()
        .first()
        .expect("block registers its WHEP endpoint")
        .internal_port;

    // Count what the viewer's payloader emits. A buffer out of the payloader
    // means the chain in front of it negotiated.
    //
    // For a run where none comes out, also count what goes in, on both sides
    // of the block's keyframe gate (#1890). The gate is a probe on the
    // payloader's sink pad, added by a handler connected before this one, so a
    // probe added here to that pad sees only what the gate passed. The pad
    // linked to it sees every buffer, the dropped ones too.
    let t0 = Instant::now();
    let before_gate = BufferCount::new();
    let past_gate = BufferCount::new();
    let before_gate_watched = Arc::new(AtomicBool::new(false));
    let payloaded = Arc::new(AtomicUsize::new(0));
    let payloaders = Arc::new(Mutex::new(Vec::<gst::glib::WeakRef<gst::Element>>::new()));
    let problems = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = &by_id[&format!("{}:whepserversink", INSTANCE)];
    {
        let payloaded = payloaded.clone();
        let payloaders = payloaders.clone();
        let before_gate = before_gate.clone();
        let past_gate = past_gate.clone();
        let before_gate_watched = before_gate_watched.clone();
        sink.connect("payloader-setup", false, move |values| {
            let consumer_id = values[1].get::<String>().unwrap_or_default();
            let payloader = values[3].get::<gst::Element>().expect("payloader");
            if consumer_id != "discovery" {
                payloaders.lock().unwrap().push(payloader.downgrade());
                if let Some(input) = payloader.static_pad("sink") {
                    past_gate.watch(&input, t0);
                    if let Some(upstream) = input.peer() {
                        before_gate.watch(&upstream, t0);
                        before_gate_watched.store(true, Ordering::SeqCst);
                    }
                }
                let payloaded = payloaded.clone();
                payloader
                    .static_pad("src")
                    .expect("payloader src pad")
                    // rtpvp8pay pushes buffer lists, rtph264pay buffers.
                    .add_probe(
                        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                        move |_, _| {
                            payloaded.fetch_add(1, Ordering::Relaxed);
                            gst::PadProbeReturn::Ok
                        },
                    );
            }
            Some(false.to_value())
        });
    }
    // For a failing run: how far the viewer's peer connection got (#1426).
    let peer_states = Arc::new(Mutex::new(Vec::<String>::new()));
    {
        let peer_states = peer_states.clone();
        sink.connect("consumer-added", false, move |values| {
            if let Some(webrtcbin) = values.get(2).and_then(|v| v.get::<gst::Element>().ok()) {
                record_peer_states(&webrtcbin, &peer_states, t0);
            }
            None
        });
    }
    // Set before the pipeline goes to NULL, so a consumer removed by the
    // teardown is told apart from one removed while the test still waits (#1500).
    let tearing_down = Arc::new(AtomicBool::new(false));
    let removed_early = Arc::new(AtomicBool::new(false));
    {
        let problems = problems.clone();
        let tearing_down = tearing_down.clone();
        let removed_early = removed_early.clone();
        sink.connect("consumer-removed", false, move |values| {
            let consumer_id = values[1].get::<String>().unwrap_or_default();
            let when = if tearing_down.load(Ordering::SeqCst) {
                "during teardown"
            } else {
                removed_early.store(true, Ordering::SeqCst);
                "while the test was still waiting"
            };
            let line = format!(
                "consumer {} removed {} at +{:.3?}",
                consumer_id,
                when,
                t0.elapsed()
            );
            problems.lock().unwrap().push(line);
            None
        });
    }

    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline goes to PLAYING");

    let posted_at = t0.elapsed();
    let outcome = post_offer(port, offer);
    let offer_result = outcome.check();
    problems.lock().unwrap().push(format!(
        "offer POST sent at +{:.3?}, returned at +{:.3?}: {:?}",
        posted_at,
        t0.elapsed(),
        outcome
    ));
    // The wait below does not run for a failed offer, so read what the
    // pipeline reported here: a failed codec discovery is an error on this
    // bus, and the server then never starts.
    let bus = pipeline.bus().expect("pipeline bus");
    if offer_result.is_err() {
        while let Some(msg) =
            bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Warning])
        {
            problems.lock().unwrap().push(format!(
                "bus message from {}: {:?}",
                msg.src().map(|s| s.name().to_string()).unwrap_or_default(),
                msg.view()
            ));
        }
        let (_, current, pending) = pipeline.state(gst::ClockTime::ZERO);
        problems.lock().unwrap().push(format!(
            "pipeline state after the failed offer: {:?} pending {:?}",
            current, pending
        ));
    }

    // Wait for the state, not for a time: the first payloaded buffer. On a
    // healthy machine it comes within about half a second (a keyframe every 15
    // frames), but a loaded macOS runner took longer than the 5 s this used to
    // wait (#1500). The deadline only bounds a session that never produces a
    // buffer, and the failure message names it. The wait also ends at once if
    // the session is removed, since no buffer can follow.
    let started = Instant::now();
    let deadline = started + PAYLOAD_WAIT;
    // A refused or unanswered offer ends the wait too: no session exists.
    while offer_result.is_ok()
        && Instant::now() < deadline
        && payloaded.load(Ordering::Relaxed) == 0
        && !removed_early.load(Ordering::SeqCst)
    {
        if let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(100),
            &[gst::MessageType::Error],
        ) {
            if let gst::MessageView::Error(err) = msg.view() {
                problems.lock().unwrap().push(format!(
                    "error from {}: {}",
                    msg.src().map(|s| s.name().to_string()).unwrap_or_default(),
                    err.error()
                ));
            }
        }
    }

    if payloaded.load(Ordering::Relaxed) == 0 {
        let (_, current, pending) = pipeline.state(gst::ClockTime::ZERO);
        problems.lock().unwrap().push(format!(
            "no payloaded buffer after {:?} (limit {:?}); payloaders created: {}; \
             session removed early: {}; pipeline state {:?} pending {:?}",
            started.elapsed(),
            PAYLOAD_WAIT,
            payloaders.lock().unwrap().len(),
            removed_early.load(Ordering::SeqCst),
            current,
            pending
        ));
        let payloader = payloaders
            .lock()
            .unwrap()
            .first()
            .and_then(|payloader| payloader.upgrade());
        // Read before `problems` is locked: the signal handlers lock it too.
        let payloader_line = describe_payloader(payloader);
        let mut problems = problems.lock().unwrap();
        problems.push(format!(
            "into the payloader, before the keyframe gate (watched: {}): {}",
            before_gate_watched.load(Ordering::SeqCst),
            before_gate.describe()
        ));
        problems.push(format!(
            "into the payloader, past the keyframe gate: {}",
            past_gate.describe()
        ));
        problems.push(payloader_line);
        let states = peer_states
            .lock()
            .map(|states| states.join("; "))
            .unwrap_or_default();
        problems.push(format!(
            "viewer webrtcbin states (empty if no consumer was added): [{states}]"
        ));
        problems.push(format!(
            "webrtcsink and webrtcbin errors and warnings since the start (this \
             process's tests run in parallel, so a line may be another test's): {:?}",
            webrtc_log_since(t0)
        ));
        // webrtcsink's bus sync handler on the session pipeline drops every
        // message, so its errors and warnings cannot be read from that bus.
        problems.push(
            "session bus not readable here; webrtcsink ends a session on an error \
             (a removal while the test was still waiting). A removal about 30 s \
             after the answer is the unconnected-viewer reaper's (CONNECT_TIMEOUT), \
             not a cause; one long before that is webrtcsink ending the session, \
             and the states and log lines above are what there is to say why"
                .to_string(),
        );
    }

    let payloader_caps = payloaders
        .lock()
        .unwrap()
        .first()
        .and_then(|payloader| payloader.upgrade())
        .and_then(|payloader| payloader.static_pad("sink"))
        .and_then(|pad| pad.current_caps());
    let structure = payloader_caps.as_ref().and_then(|caps| caps.structure(0));
    let level = structure.and_then(|s| s.get::<String>("level").ok());
    let media_type = structure.map(|s| s.name().to_string());
    let video_caps = sink.property::<gst::Caps>("video-caps").to_string();
    tearing_down.store(true, Ordering::SeqCst);
    let _ = pipeline.set_state(gst::State::Null);
    let problems = problems.lock().unwrap().clone();
    Viewer {
        payloaded: payloaded.load(Ordering::Relaxed),
        level,
        media_type,
        video_caps,
        offer: offer_result,
        problems,
    }
}

#[test]
#[serial_test::serial(gl)]
fn baseline_offer_gets_high_profile_video() {
    if !plugins_available() {
        return;
    }
    let viewer = viewer_payloaded_buffers(Some("high"), 320, 240, 30);
    viewer.assert_offer_accepted();
    assert!(
        viewer.payloaded > 0,
        "a viewer offering H.264 Baseline got no High profile video \
         (payloaded {} buffers; {:?})",
        viewer.payloaded,
        viewer.problems
    );
}

/// 720p at 60 fps is level 3.2, one step above the 3.1 every Chrome H.264
/// payload type offers.
#[test]
#[serial_test::serial(gl)]
fn level_3_1_offer_gets_720p60_video() {
    if !plugins_available() {
        return;
    }
    let viewer = viewer_payloaded_buffers(Some("high"), 1280, 720, 60);
    viewer.assert_offer_accepted();
    assert_eq!(
        viewer.level.as_deref(),
        Some("3.2"),
        "the encoder has to produce a level above the offered 3.1 for this \
         test to mean anything ({:?})",
        viewer.problems
    );
    assert!(
        viewer.payloaded > 0,
        "a viewer offering H.264 level 3.1 got no level 3.2 video \
         (payloaded {} buffers; {:?})",
        viewer.payloaded,
        viewer.problems
    );
}

/// Raw input is encoded inside the block, and the encoder reads the same
/// level list: without the strip, x264enc refuses 1080p ("Frame size larger
/// than level 31 allows") and the viewer gets nothing.
#[test]
#[serial_test::serial(gl)]
fn level_3_1_offer_gets_1080p_video_encoded_by_the_block() {
    if !plugins_available() {
        return;
    }
    let viewer = viewer_payloaded_buffers(None, 1920, 1080, 30);
    viewer.assert_offer_accepted();
    assert!(
        viewer.payloaded > 0,
        "a viewer offering H.264 level 3.1 got no 1080p video from the \
         block's encoder (payloaded {} buffers; {:?})",
        viewer.payloaded,
        viewer.problems
    );
    assert_eq!(
        viewer.level.as_deref(),
        Some("4"),
        "the block's encoder should produce level 4 for 1080p30 ({:?})",
        viewer.problems
    );
}

/// VP8 from the Video Encoder block reaches a viewer that offers only VP8.
/// Fails if the block's VP8 output cannot be payloaded, or if WHEP Output
/// stops passing encoded VP8 through to a viewer.
#[test]
#[serial_test::serial(gl)]
fn vp8_offer_gets_vp8_from_the_video_encoder_block() {
    if !plugins_available() || !common::plugins_available(&["vp8enc", "rtpvp8pay"]) {
        return;
    }
    let viewer = viewer_payloaded(Input::Vp8Block, VP8_OFFER, 320, 240, 30);
    viewer.assert_offer_accepted();
    assert!(
        viewer.payloaded > 0,
        "a viewer offering VP8 got no VP8 from the Video Encoder block \
         (payloaded {} buffers; {:?})",
        viewer.payloaded,
        viewer.problems
    );
}

/// A browser offers H.264, VP9 and AV1 ahead of VP8. With VP8 from the Video
/// Encoder block, the viewer gets VP8 and the sink offers only VP8. Fails if
/// WHEP Output stops limiting `video-caps` to encoded VP8 input (it then logs
/// "Unknown video codec" and keeps every codec in `video-caps`).
#[test]
#[serial_test::serial(gl)]
fn browser_offer_gets_vp8_from_the_video_encoder_block() {
    if !plugins_available() || !common::plugins_available(&["vp8enc", "rtpvp8pay"]) {
        return;
    }
    let viewer = viewer_payloaded(Input::Vp8Block, BROWSER_OFFER, 320, 240, 30);
    viewer.assert_offer_accepted();
    assert_eq!(
        viewer.video_caps, "video/x-vp8",
        "WHEP Output did not limit video-caps to the VP8 that arrived ({:?})",
        viewer.problems
    );
    assert_eq!(
        viewer.media_type.as_deref(),
        Some("video/x-vp8"),
        "a browser offering VP8 among others did not get VP8 ({:?})",
        viewer.problems
    );
    assert!(
        viewer.payloaded > 0,
        "a browser offering VP8 among others got no VP8 \
         (payloaded {} buffers; {:?})",
        viewer.payloaded,
        viewer.problems
    );
}
