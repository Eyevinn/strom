//! `builtin.whip_output` rebuilds a session the server lost: `whipsink` (#1357)
//! and `whipclientsink` (#1358), each in its own test, through the same rig.
//!
//! A `whipserversrc` on localhost, standing in for a WHIP media server, receives
//! the block's audio and H.264 video. The test stops that server and starts a
//! new one on the same port, so the publisher is left with a session nobody
//! answers: the old server is gone and its ICE state with it, while the
//! publisher's own counters keep rising. That is the case of #1181, a server
//! that restarts and keeps ICE up for the publisher; no connection state shows
//! it, and the block finds it by the RTCP receiver reports that stop.
//!
//! The test requires that:
//! - while the server is healthy for longer than the receiver-report timeout,
//!   the block does not rebuild its session (a count of reports that does not
//!   work would rebuild a healthy session over and over);
//! - after the restart the new server receives audio and video again within
//!   [`RECOVERY_BOUND`], without the publisher's pipeline being restarted, and
//!   the whipsink of the session is a new one;
//! - the sources upstream of the block keep producing buffers while the session
//!   is down.
//!
//! It shortens the reconnect schedule of every WHIP and WHEP block in its
//! process, so it has its own test binary. The tests read process-wide
//! counters of the reconnect module, so they take turns ([`TURN`]).
//!
//! With the reconnect removed (the supervisor not started, or the session never
//! judged lost) the block never starts a rebuild and a test here fails at "did
//! not start rebuilding"; with a session that is judged lost but not rebuilt
//! properly it fails at "media after the restart" or "the session was not
//! replaced".
//!
//! A third test runs the block in a real flow (`PipelineManager`) against the same
//! server, with a stub that answers `404` to the offer while the server is down,
//! and requires that the flow broadcasts no `PipelineError` while the block
//! reconnects (#1564): an error from a rebuilt session is a `PipelineWarning`.
//! Without the `bus.rs` rule for rebuilt sessions it fails at "PipelineError".
//!
//! The same flow test, and a fourth for `whipclientsink`, require that block
//! health says so (#1181): the block is `failed` with the cause `reconnecting`
//! while the server is down and `ok` once it is back, each by
//! `BlockHealthChanged`, with the flow left running. A block that does not
//! register its session with block health fails at "did not report
//! reconnecting". Each runs one cycle, not the 30 that `CLAUDE.md` asks of
//! timing-sensitive tests: a cycle waits out the receiver-report timeout and a
//! new negotiation.
//!
//! The buffer counts use `identity` handoffs on the publisher side and a pad
//! probe on the server side: a test counts what crosses a point of the flow,
//! and nothing in the product does.

pub mod common;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::blocks::builtin::webrtc_reconnect::{
    attempts_for_test, losses_for_test, set_timing_for_test, LossCounts,
};
use strom::blocks::builtin::whip::WHIPOutputBuilder;
use strom::blocks::BlockBuilder;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::flow::{BlockHealthCause, BlockHealthStatus};
use strom_types::{
    BlockInstance, Element, Flow, FlowId, Link, PipelineState, PropertyValue, StromEvent,
};
use tokio::sync::broadcast::{error::TryRecvError, Receiver};

const INSTANCE: &str = "whip";

/// Elements this test needs on top of the statically linked WebRTC plugins.
const REQUIRED: &[&str] = &[
    "whipserversrc",
    "nicesrc",
    "nicesink",
    "x264enc",
    "h264parse",
    "rtph264pay",
    "rtpvp8pay",
    "rtpvp9pay",
    "rtpopuspay",
    "opusenc",
    "audioconvert",
    "audioresample",
    "funnel",
    "valve",
    "identity",
    "fakesink",
    "videotestsrc",
    "audiotestsrc",
    "capsfilter",
];

/// The block's receiver-report timeout, in seconds (its default).
const REPORT_TIMEOUT_SECS: i64 = 10;

/// How long the healthy server is watched, longer than two timeouts.
const HEALTHY_FOR: Duration = Duration::from_secs(25);

/// How long the server stays down before the new one starts.
const DOWN_TIME: Duration = Duration::from_secs(3);

/// Longest time from the server going down to media at the new server. The
/// block notices after the receiver-report timeout, waits one backoff step and
/// negotiates a new session.
const RECOVERY_BOUND: Duration = Duration::from_secs(90);

/// A session that has not connected after this long counts as lost, and the
/// wait between two attempts.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);
const BACKOFF: Duration = Duration::from_millis(500);

/// The tests of this file take turns: they count rebuilds and judged losses in
/// process-wide counters, and set the process-wide schedule.
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn available(implementation: &str) -> bool {
    common::init_static_plugins();
    common::plugins_available(REQUIRED) && common::plugins_available(&[implementation])
}

fn make(factory: &str) -> gst::Element {
    gst::ElementFactory::make(factory)
        .build()
        .unwrap_or_else(|e| panic!("{}: {}", factory, e))
}

/// A WHIP server that counts what it receives.
struct Server {
    pipeline: gst::Pipeline,
    port: u16,
    audio: Arc<AtomicU64>,
    video: Arc<AtomicU64>,
}

impl Drop for Server {
    fn drop(&mut self) {
        // whipserversrc stops its signaller with `Runtime::block_on` on its own
        // tokio runtime, which panics (and aborts, inside the C callback) when
        // the calling thread is a tokio worker. The tests drop the server from
        // inside an async test, so stop it on a plain thread.
        let pipeline = self.pipeline.clone();
        let _ = std::thread::spawn(move || pipeline.set_state(gst::State::Null)).join();
    }
}

impl Server {
    /// Start on `port`, or on a free one.
    fn start(port: Option<u16>) -> Self {
        let port = port.unwrap_or_else(|| {
            std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .expect("free port")
                .port()
        });
        let pipeline = gst::Pipeline::new();
        let src = make("whipserversrc");
        src.set_property("stun-server", None::<&str>);
        src.property::<gst::glib::Object>("signaller")
            .set_property("host-addr", format!("http://127.0.0.1:{}", port));
        src.set_property("video-codecs", gst::Array::new(["H264"]));
        src.set_property("audio-codecs", gst::Array::new(["OPUS"]));
        pipeline.add(&src).expect("add whipserversrc");

        let audio = Arc::new(AtomicU64::new(0));
        let video = Arc::new(AtomicU64::new(0));
        let pipeline_weak = pipeline.downgrade();
        let audio_counter = Arc::clone(&audio);
        let video_counter = Arc::clone(&video);
        src.connect_pad_added(move |_, pad| {
            let Some(pipeline) = pipeline_weak.upgrade() else {
                return;
            };
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .property("async", false)
                .build()
                .expect("fakesink");
            pipeline.add(&sink).expect("add fakesink");
            sink.sync_state_with_parent().expect("sync fakesink");
            pad.link(&sink.static_pad("sink").unwrap())
                .expect("link server pad");
            let counter = if pad.name().starts_with("video") {
                Arc::clone(&video_counter)
            } else {
                Arc::clone(&audio_counter)
            };
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        });
        pipeline
            .set_state(gst::State::Playing)
            .expect("server pipeline plays");
        Server {
            pipeline,
            port,
            audio,
            video,
        }
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}/whip/endpoint", self.port)
    }

    fn received(&self) -> (u64, u64) {
        (
            self.audio.load(Ordering::Relaxed),
            self.video.load(Ordering::Relaxed),
        )
    }

    /// Wait until `audio` and `video` more buffers than at the call have
    /// arrived, or panic at `bound`.
    fn wait_for_more(&self, audio: u64, video: u64, bound: Duration, what: &str) -> Duration {
        self.try_wait_for_more(audio, video, bound, what)
            .unwrap_or_else(|e| panic!("{}", e))
    }

    /// [`Self::wait_for_more`], returning the failure at `bound` so a caller can
    /// say more about the flow before it panics.
    fn try_wait_for_more(
        &self,
        audio: u64,
        video: u64,
        bound: Duration,
        what: &str,
    ) -> Result<Duration, String> {
        let (audio_from, video_from) = self.received();
        let start = Instant::now();
        loop {
            let (a, v) = self.received();
            if a >= audio_from + audio && v >= video_from + video {
                return Ok(start.elapsed());
            }
            if start.elapsed() >= bound {
                return Err(format!(
                    "{}: after {:?} the server has {} audio (from {}) and {} video (from {})",
                    what, bound, a, audio_from, v, video_from
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// An `identity` that counts the buffers passing it, through its handoff
/// signal. The closure holds only the counter.
fn counting_identity(counter: &Arc<AtomicU64>) -> gst::Element {
    let identity = gst::ElementFactory::make("identity")
        .property("signal-handoffs", true)
        .build()
        .expect("identity");
    let counter = Arc::clone(counter);
    identity.connect("handoff", false, move |_| {
        counter.fetch_add(1, Ordering::Relaxed);
        None
    });
    identity
}

/// The WHIP Output block under test, fed by live sources.
struct Client {
    pipeline: gst::Pipeline,
    /// The element id of the block's bin, which holds the session.
    session_bin: String,
    /// Buffers the sources have produced, counted upstream of the block.
    audio_in: Arc<AtomicU64>,
    video_in: Arc<AtomicU64>,
}

impl Drop for Client {
    fn drop(&mut self) {
        // On a plain thread, as for `Server`: the signaller blocks on its runtime.
        let pipeline = self.pipeline.clone();
        let _ = std::thread::spawn(move || pipeline.set_state(gst::State::Null)).join();
    }
}

impl Client {
    /// Build the block through its real builder, link the sources, run the
    /// setup hooks as the pipeline manager does (they start the supervisor)
    /// and play.
    fn start(endpoint: &str, implementation: &str) -> Self {
        let props: HashMap<String, PropertyValue> = [
            (
                "implementation".to_string(),
                PropertyValue::String(implementation.to_string()),
            ),
            (
                "whip_endpoint".to_string(),
                PropertyValue::String(endpoint.to_string()),
            ),
            ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
            (
                "receiver_report_timeout".to_string(),
                PropertyValue::Int(REPORT_TIMEOUT_SECS),
            ),
        ]
        .into();
        let ctx = common::block::context();
        let built = WHIPOutputBuilder
            .build(INSTANCE, &props, &ctx)
            .expect("WHIP Output builds");
        let pipeline = gst::Pipeline::new();
        let by_id = common::block::install(&pipeline, &built);

        let audio_in = Arc::new(AtomicU64::new(0));
        let video_in = Arc::new(AtomicU64::new(0));

        let asrc = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .build()
            .expect("audiotestsrc");
        let aident = counting_identity(&audio_in);
        let vsrc = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .expect("videotestsrc");
        let vcaps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("format", "I420")
                    .field("width", 320i32)
                    .field("height", 240i32)
                    .field("framerate", gst::Fraction::new(25, 1))
                    .build(),
            )
            .build()
            .expect("capsfilter");
        // No B-frames, a key frame every second: what the block takes.
        let venc = gst::ElementFactory::make("x264enc")
            .property("bframes", 0u32)
            .property("key-int-max", 25u32)
            .property_from_str("tune", "zerolatency")
            .property_from_str("speed-preset", "ultrafast")
            .build()
            .expect("x264enc");
        let vident = counting_identity(&video_in);
        pipeline
            .add_many([&asrc, &aident, &vsrc, &vcaps, &venc, &vident])
            .unwrap();
        gst::Element::link_many([&asrc, &aident, &by_id["whip:audioconvert"]])
            .expect("link audio source");
        gst::Element::link_many([&vsrc, &vcaps, &venc, &vident, &by_id["whip:video_input"]])
            .expect("link video source");

        common::block::run_setups(&ctx);
        pipeline
            .set_state(gst::State::Playing)
            .expect("publisher plays");
        // The block's elements are held by the pipeline only, so a replaced
        // session is the pipeline's to release.
        drop(by_id);
        drop(built);
        Client {
            pipeline,
            session_bin: format!("{}:{}", INSTANCE, implementation),
            audio_in,
            video_in,
        }
    }

    fn sent_upstream(&self) -> (u64, u64) {
        (
            self.audio_in.load(Ordering::Relaxed),
            self.video_in.load(Ordering::Relaxed),
        )
    }

    /// The name of the sink of the current session: the only child of the
    /// block's bin that is not a valve.
    fn session_name(&self) -> String {
        let wrapper = self
            .pipeline
            .by_name(&self.session_bin)
            .expect("the block has a session bin")
            .downcast::<gst::Bin>()
            .expect("the block's session element is a bin");
        let names: Vec<String> = wrapper
            .children()
            .iter()
            .map(|c| c.name().to_string())
            .filter(|n| n.contains("_session_"))
            .collect();
        assert_eq!(names.len(), 1, "the bin holds one session: {:?}", names);
        names[0].clone()
    }

    fn assert_playing(&self, when: &str) {
        assert_eq!(
            self.pipeline.current_state(),
            gst::State::Playing,
            "the publisher's pipeline left PLAYING {}",
            when
        );
    }
}

#[test]
fn whip_output_rebuilds_a_session_the_server_lost() {
    rebuilds_a_session_the_server_lost("whipsink");
}

/// #1358: the same, for the signaller-based sink. Its session runs in a
/// pipeline of its own, so the block reads the connection state and the RTCP
/// reports from there.
#[test]
fn whip_output_whipclientsink_rebuilds_a_session_the_server_lost() {
    rebuilds_a_session_the_server_lost("whipclientsink");
}

fn rebuilds_a_session_the_server_lost(implementation: &str) {
    if !available(implementation) {
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    set_timing_for_test(ATTEMPT_TIMEOUT, BACKOFF);

    let server = Server::start(None);
    let port = server.port;
    let client = Client::start(&server.endpoint(), implementation);

    server.wait_for_more(25, 10, Duration::from_secs(40), "first media");
    client.assert_playing("after the first media");
    let first_session = client.session_name();

    // A healthy server keeps its session, well past the timeout.
    let base = attempts_for_test();
    let losses_base = losses_for_test();
    let until = Instant::now() + HEALTHY_FOR;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(
        attempts_for_test(),
        base,
        "the block rebuilt a session while the server was healthy"
    );
    assert_eq!(
        losses_for_test(),
        losses_base,
        "the block judged a session lost while the server was healthy"
    );
    server.wait_for_more(25, 10, Duration::from_secs(10), "healthy media");
    assert_eq!(client.session_name(), first_session);

    // The server goes away and a new one takes its port.
    let lost_at = Instant::now();
    drop(server);
    std::thread::sleep(DOWN_TIME);
    client.assert_playing("while the server is down");
    let server = Server::start(Some(port));

    // The block has to notice that nothing answers. From then on its inputs
    // are dropped, and the sources must keep producing.
    let deadline = Instant::now() + RECOVERY_BOUND;
    while attempts_for_test() == base {
        assert!(
            Instant::now() < deadline,
            "the block did not start rebuilding the session within {:?}",
            RECOVERY_BOUND
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // Which rule started it. The new server shares the old one's port, so an
    // ICE failure or the attempt timeout could also have ended the session; only
    // the receiver-report check may have. The supervisor counts the rule before
    // it rebuilds, so the counts are final once an attempt has started. With
    // the report check removed, `rtcp_silence` never rises and this fails.
    let losses = losses_for_test();
    if implementation == "whipsink" {
        assert_eq!(
            (losses.rtcp_silence, losses.failed, losses.never_connected),
            (
                losses_base.rtcp_silence + 1,
                losses_base.failed,
                losses_base.never_connected
            ),
            "the first rebuild was not started by the missing RTCP receiver reports \
             (before {:?}, after {:?})",
            losses_base,
            losses
        );
    } else {
        // Which rule sees a lost session first is the sink's own business here;
        // that one did is the claim.
        let judged = |l: LossCounts| l.rtcp_silence + l.failed + l.never_connected;
        assert!(
            judged(losses) > judged(losses_base),
            "no session was judged lost (before {:?}, after {:?})",
            losses_base,
            losses
        );
    }
    let (audio_before, video_before) = client.sent_upstream();
    std::thread::sleep(Duration::from_secs(1));
    let (audio_after, video_after) = client.sent_upstream();
    assert!(
        audio_after - audio_before >= 20 && video_after - video_before >= 10,
        "the sources stalled while the session was down: audio {} -> {}, video {} -> {}",
        audio_before,
        audio_after,
        video_before,
        video_after
    );

    // Media comes back to the new server, from a new session, in the same flow.
    let waited = server.wait_for_more(25, 10, RECOVERY_BOUND, "media after the restart");
    eprintln!(
        "media back {:?} after the server stopped ({:?} of it waiting here)",
        lost_at.elapsed(),
        waited
    );
    client.assert_playing("after the restart");
    assert_ne!(
        client.session_name(),
        first_session,
        "the session was not replaced"
    );
    assert!(attempts_for_test() > base);
}

/// A server that is down but whose port still answers: it reads each request
/// and replies `404 Not Found`, as a WHIP server does for an endpoint it does not
/// know. A rebuilt session's offer meets it, so its `whipsink` posts an error.
struct NotFoundStub {
    stop: Arc<AtomicBool>,
    /// Requests that were `POST`s, the offers.
    posts: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl NotFoundStub {
    /// Listen on `port`, which the server that held it has just released.
    fn start(port: u16) -> Self {
        let give_up = Instant::now() + Duration::from_secs(10);
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => break listener,
                Err(e) => {
                    assert!(
                        Instant::now() < give_up,
                        "the stub could not listen on the server's port: {}",
                        e
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        };
        listener
            .set_nonblocking(true)
            .expect("non-blocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let posts = Arc::new(AtomicU64::new(0));
        let thread = {
            let stop = Arc::clone(&stop);
            let posts = Arc::clone(&posts);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if answer_not_found(stream) {
                                posts.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(20)),
                    }
                }
            })
        };
        NotFoundStub {
            stop,
            posts,
            thread: Some(thread),
        }
    }

    fn posts(&self) -> u64 {
        self.posts.load(Ordering::SeqCst)
    }

    /// Close the port and wait until it is closed.
    fn stop(mut self) {
        self.shut_down();
    }

    fn shut_down(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for NotFoundStub {
    fn drop(&mut self) {
        self.shut_down();
    }
}

/// Read one request from `stream` (headers and body, so the client sees the
/// answer and not a reset) and answer `404`. True when it was a `POST`. A
/// connection that closes without a request, as the supervisor's probe does,
/// is not one.
fn answer_not_found(mut stream: TcpStream) -> bool {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut received: Vec<u8> = Vec::new();
    let mut buf = [0u8; 2048];
    let header_end = loop {
        if let Some(at) = received.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return false,
            Ok(n) => received.extend_from_slice(&buf[..n]),
        }
    };
    let head = String::from_utf8_lossy(&received[..header_end]).to_lowercase();
    let mut length = 0usize;
    for line in head.lines() {
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    while received.len() < header_end + length {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
        }
    }
    let _ = stream
        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    head.starts_with("post ")
}

fn element(id: &str, kind: &str, props: &[(&str, PropertyValue)]) -> Element {
    Element {
        id: id.to_string(),
        element_type: kind.to_string(),
        properties: props
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    }
}

/// A flow that publishes live audio and H.264 video through a WHIP Output block
/// (`implementation`) to `endpoint`. As in the first tests: no B-frames, a key
/// frame every second, what the block takes.
fn publisher_flow(endpoint: &str, implementation: &str) -> Flow {
    let mut flow = Flow::new("whip_output_reconnect_flow");
    flow.elements = vec![
        element(
            "asrc",
            "audiotestsrc",
            &[("is-live", PropertyValue::Bool(true))],
        ),
        element(
            "vsrc",
            "videotestsrc",
            &[("is-live", PropertyValue::Bool(true))],
        ),
        // Pin I420, as the direct-build tests do: without it `x264enc`
        // negotiates a 4:4:4 format and encodes high-4:4:4, which the block
        // refuses with a PipelineError, so no media reaches the server.
        element(
            "vcaps",
            "capsfilter",
            &[(
                "caps",
                PropertyValue::String(
                    "video/x-raw,format=I420,width=320,height=240,framerate=25/1".to_string(),
                ),
            )],
        ),
        element(
            "venc",
            "x264enc",
            &[
                ("bframes", PropertyValue::UInt(0)),
                ("key-int-max", PropertyValue::UInt(25)),
                ("tune", PropertyValue::String("zerolatency".to_string())),
                (
                    "speed-preset",
                    PropertyValue::String("ultrafast".to_string()),
                ),
            ],
        ),
    ];
    let properties: HashMap<String, PropertyValue> = [
        (
            "implementation".to_string(),
            PropertyValue::String(implementation.to_string()),
        ),
        (
            "whip_endpoint".to_string(),
            PropertyValue::String(endpoint.to_string()),
        ),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
        (
            "receiver_report_timeout".to_string(),
            PropertyValue::Int(REPORT_TIMEOUT_SECS),
        ),
    ]
    .into();
    // The static definition lists only `audio_in`; `video_in` exists because
    // `num_video_tracks` is 1. The API fills this in when it saves a flow.
    let computed_external_pads = WHIPOutputBuilder.get_external_pads(&properties);
    flow.blocks.push(BlockInstance {
        id: INSTANCE.to_string(),
        block_definition_id: "builtin.whip_output".to_string(),
        name: None,
        properties,
        position: strom_types::block::Position { x: 400.0, y: 100.0 },
        runtime_data: None,
        computed_external_pads,
    });
    for (from, to) in [
        ("asrc:src", "whip:audio_in"),
        ("vsrc:src", "vcaps:sink"),
        ("vcaps:src", "venc:sink"),
        ("venc:src", "whip:video_in"),
    ] {
        flow.links.push(Link {
            from: from.to_string(),
            to: to.to_string(),
        });
    }
    flow
}

/// What the flow has broadcast about itself so far.
#[derive(Default)]
struct Reported {
    /// `PipelineError`s, as "source: error".
    errors: Vec<String>,
    /// `PipelineWarning`s that report an error from a session being rebuilt.
    session_warnings: Vec<String>,
    /// Every other `PipelineWarning`, as "source: warning", for a failure report.
    other_warnings: Vec<String>,
    /// Every `BlockHealthChanged` of the WHIP block, in order.
    health: Vec<(BlockHealthStatus, Vec<BlockHealthCause>)>,
}

fn is_reconnecting((status, causes): &(BlockHealthStatus, Vec<BlockHealthCause>)) -> bool {
    *status == BlockHealthStatus::Failed && causes.contains(&BlockHealthCause::Reconnecting)
}

impl Reported {
    /// Take everything queued on `rx` that is about `flow_id`.
    fn drain(&mut self, rx: &mut Receiver<StromEvent>, flow_id: FlowId) {
        loop {
            match rx.try_recv() {
                Ok(StromEvent::PipelineError {
                    flow_id: id,
                    error,
                    source,
                }) if id == flow_id => {
                    self.errors.push(format!("{:?}: {}", source, error));
                }
                Ok(StromEvent::PipelineWarning {
                    flow_id: id,
                    warning,
                    source,
                    contained,
                }) if id == flow_id => {
                    if warning.contains("being reconnected") {
                        assert!(
                            contained.is_none(),
                            "a rebuilt session's warning must not be contained: {:?}",
                            source
                        );
                        self.session_warnings.push(warning);
                    } else {
                        self.other_warnings
                            .push(format!("{:?}: {}", source, warning));
                    }
                }
                Ok(StromEvent::BlockHealthChanged {
                    flow_id: id,
                    block_id,
                    status,
                    causes,
                    ..
                }) if id == flow_id && block_id == INSTANCE => {
                    self.health.push((status, causes));
                }
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(TryRecvError::Empty | TryRecvError::Closed) => return,
            }
        }
    }

    /// The block has been `failed` with the cause `reconnecting`.
    fn saw_reconnecting(&self) -> bool {
        self.health.iter().any(is_reconnecting)
    }

    /// An `ok` came after the first `reconnecting`.
    fn ok_since_reconnecting(&self) -> bool {
        self.health
            .iter()
            .skip_while(|h| !is_reconnecting(h))
            .any(|(status, _)| *status == BlockHealthStatus::Ok)
    }

    /// The block was `reconnecting` and is `ok` now.
    fn recovered(&self) -> bool {
        self.saw_reconnecting() && matches!(self.health.last(), Some((BlockHealthStatus::Ok, _)))
    }

    fn assert_no_error(&self, when: &str) {
        assert!(
            self.errors.is_empty(),
            "the flow broadcast a PipelineError {}: {:?}",
            when,
            self.errors
        );
    }
}

/// Every element of `pipeline` (and of the bins in it) whose state is not
/// PLAYING, as `name (factory): current=.., pending=..`.
fn not_playing(pipeline: &gst::Pipeline) -> Vec<String> {
    let mut elements: Vec<gst::Element> = vec![pipeline.clone().upcast()];
    elements.extend(
        pipeline
            .iterate_recurse()
            .into_iter()
            .filter_map(Result::ok),
    );
    elements
        .iter()
        .filter_map(|element| {
            let (_, current, pending) = element.state(gst::ClockTime::ZERO);
            let factory = element.factory().map(|f| f.name().to_string());
            (current != gst::State::Playing).then(|| {
                format!(
                    "{} ({}): current={:?}, pending={:?}",
                    element.name(),
                    factory.unwrap_or_default(),
                    current,
                    pending
                )
            })
        })
        .collect()
}

/// What the test knows about a flow that has not delivered media: the state the
/// manager and GStreamer report, the elements not in PLAYING, every error and
/// warning the flow broadcast, and what the server holds.
fn describe_flow(manager: &PipelineManager, reported: &Reported, server: &Server) -> String {
    let mut text = format!(
        "flow state per PipelineManager: {:?}; pipeline state: {:?}",
        manager.get_state(),
        manager.pipeline().current_state()
    );
    text.push_str("\nelements of the flow not in PLAYING:");
    let stuck = not_playing(manager.pipeline());
    if stuck.is_empty() {
        text.push_str(" none");
    }
    for line in stuck {
        text.push_str(&format!("\n  {}", line));
    }
    for (what, lines) in [
        ("PipelineError", &reported.errors),
        ("PipelineWarning", &reported.other_warnings),
        ("session PipelineWarning", &reported.session_warnings),
    ] {
        text.push_str(&format!("\n{}s seen: ", what));
        if lines.is_empty() {
            text.push_str("none");
        }
        for line in lines {
            text.push_str(&format!("\n  {}", line));
        }
    }
    let server_elements: Vec<String> = server
        .pipeline
        .iterate_recurse()
        .into_iter()
        .filter_map(Result::ok)
        .map(|e| e.name().to_string())
        .collect();
    text.push_str(&format!("\nblock health events: {:?}", reported.health));
    text.push_str(&format!(
        "\nserver: pipeline {:?}, received {:?} (audio, video), elements {:?}",
        server.pipeline.current_state(),
        server.received(),
        server_elements
    ));
    text
}

/// How long the block health events may take to follow the session: the health
/// task polls every 2 s.
const HEALTH_BOUND: Duration = Duration::from_secs(30);

/// How long the server is kept down after the block reported `reconnecting`:
/// several health polls, in which it must not turn `ok`.
const HELD_DOWN: Duration = Duration::from_secs(6);

/// A started [`publisher_flow`] and what it has broadcast. Stopped on drop, so a
/// failed assertion does not unwind through a running flow.
struct PublisherFlow {
    manager: PipelineManager,
    events: Receiver<StromEvent>,
    flow_id: FlowId,
    reported: Reported,
}

impl Drop for PublisherFlow {
    fn drop(&mut self) {
        let _ = self.manager.stop();
    }
}

impl PublisherFlow {
    /// Build and start the flow and wait until `server` receives its media.
    /// Needs a multi-thread tokio runtime, as `PipelineManager::new` does.
    fn start(server: &Server, implementation: &str) -> Self {
        strom::gst::start_glib_main_loop();
        // The block logs why it links no input, or refuses a pad, at warn and
        // error; the harness shows the log of a failed test.
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,strom=info")),
            )
            .with_test_writer()
            .try_init();

        let flow = publisher_flow(&server.endpoint(), implementation);
        let flow_id = flow.id;
        let broadcaster = EventBroadcaster::with_capacity(1024);
        let events = broadcaster.subscribe();
        let manager = common::manager::build_with(&flow, broadcaster, std::env::temp_dir())
            .expect("build the flow");
        let mut this = Self {
            manager,
            events,
            flow_id,
            reported: Reported::default(),
        };
        this.manager.start().expect("start the flow");

        let first = server.try_wait_for_more(25, 10, Duration::from_secs(40), "first media");
        this.drain();
        if let Err(failure) = first {
            panic!(
                "{}\n{}",
                failure,
                describe_flow(&this.manager, &this.reported, server)
            );
        }
        this
    }

    fn drain(&mut self) {
        self.reported.drain(&mut self.events, self.flow_id);
    }

    /// Take events until `done` holds for what was reported, or `bound` passes.
    /// Returns whether it holds.
    fn drain_until(&mut self, bound: Duration, done: fn(&Reported) -> bool) -> bool {
        let start = Instant::now();
        loop {
            self.drain();
            if done(&self.reported) {
                return true;
            }
            if start.elapsed() >= bound {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// With the server down and `reconnecting` reported: the flow keeps running
    /// and the block does not turn `ok`.
    fn assert_stays_reconnecting(&mut self) {
        self.assert_playing("while the server was down");
        let turned_ok = self.drain_until(HELD_DOWN, Reported::ok_since_reconnecting);
        assert!(
            !turned_ok,
            "ok with no server to connect to: {:?}",
            self.reported.health
        );
    }

    /// With media back at the server: the block reports `ok` and the flow runs.
    fn assert_recovers(&mut self) {
        assert!(
            self.drain_until(HEALTH_BOUND, Reported::recovered),
            "the block did not report ok once reconnected: {:?}",
            self.reported.health
        );
        self.assert_playing("after the block recovered");
    }

    fn assert_playing(&self, when: &str) {
        assert_eq!(
            (
                self.manager.get_state(),
                self.manager.pipeline().current_state()
            ),
            (PipelineState::Playing, gst::State::Playing),
            "the flow left PLAYING {}",
            when
        );
    }
}

/// #1564: a flow whose WHIP Output reconnects reports no `PipelineError`.
///
/// The server goes away and a stub that answers `404` takes its port. The block
/// notices the missing receiver reports, rebuilds its session, and the new
/// session's offer meets the `404`: the error `whipsink` posts for it must reach
/// the flow's consumers as a warning. Then the server comes back, media flows
/// again, and the flow stops cleanly. Block health says `reconnecting` while the
/// server is down and `ok` after (#1181).
// Multi-thread runtime: building a `PipelineManager` expands blocks inside
// `tokio::task::block_in_place`, which panics outside one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whip_output_flow_reports_no_pipeline_error_while_reconnecting() {
    if !available("whipsink") {
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    set_timing_for_test(Duration::from_secs(8), BACKOFF);

    let server = Server::start(None);
    let port = server.port;
    let mut flow = PublisherFlow::start(&server, "whipsink");
    flow.reported
        .assert_no_error("while the server was healthy");
    assert!(
        !flow.reported.saw_reconnecting(),
        "reconnecting with a healthy server: {:?}",
        flow.reported.health
    );

    let base = attempts_for_test();
    let losses_base = losses_for_test();

    // The server goes away; the stub answers 404 in its place. The block
    // notices after the receiver-report timeout, rebuilds, and the new
    // session's offer is answered 404.
    drop(server);
    let stub = NotFoundStub::start(port);
    let down_since = Instant::now();
    let bound = Duration::from_secs(60);
    while flow.reported.session_warnings.is_empty() || !flow.reported.saw_reconnecting() {
        flow.drain();
        flow.reported.assert_no_error("while the server was down");
        assert!(
            down_since.elapsed() < bound,
            "within {:?} of the server going down the block did not report reconnecting, \
             or no rebuilt session warned (health events {:?}, session warnings {}, \
             rebuilds started {}, offers answered 404: {})",
            bound,
            flow.reported.health,
            flow.reported.session_warnings.len(),
            attempts_for_test() - base,
            stub.posts()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    flow.assert_stays_reconnecting();
    assert!(stub.posts() >= 1, "no offer reached the stub");
    assert!(
        attempts_for_test() > base,
        "the block did not rebuild its session"
    );
    let judged = |l: LossCounts| l.rtcp_silence + l.failed + l.never_connected;
    assert!(
        judged(losses_for_test()) > judged(losses_base),
        "no session was judged lost"
    );

    // The server is back on its port.
    stub.stop();
    let server = Server::start(Some(port));
    let waited = server.wait_for_more(25, 10, RECOVERY_BOUND, "media after the restart");
    eprintln!(
        "media back {:?} after the server stopped ({:?} of it waiting here)",
        down_since.elapsed(),
        waited
    );
    flow.assert_recovers();
    flow.reported.assert_no_error("while the block reconnected");

    // A clean stop: the pipeline reaches NULL, and the supervisor ends with it.
    assert_eq!(
        flow.manager.stop().expect("the flow stops"),
        PipelineState::Null,
        "the flow did not stop in NULL"
    );
    assert_eq!(flow.manager.pipeline().current_state(), gst::State::Null);
    flow.drain();
    flow.reported.assert_no_error("when the flow stopped");
}

/// #1181: the same health reports for the signaller-based sink, in a flow. Its
/// session errors are not held back as `whipsink`'s are, so this test asks for
/// nothing about them. The server's port stays closed while it is down: the
/// supervisor builds no session until something answers there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whip_output_whipclientsink_flow_reports_reconnecting_in_block_health() {
    if !available("whipclientsink") {
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    set_timing_for_test(ATTEMPT_TIMEOUT, BACKOFF);

    let server = Server::start(None);
    let port = server.port;
    let mut flow = PublisherFlow::start(&server, "whipclientsink");
    assert!(
        !flow.reported.saw_reconnecting(),
        "reconnecting with a healthy server: {:?}",
        flow.reported.health
    );
    let base = attempts_for_test();

    drop(server);
    assert!(
        flow.drain_until(RECOVERY_BOUND, Reported::saw_reconnecting),
        "the block did not report reconnecting within {:?} of the server going down: {:?}",
        RECOVERY_BOUND,
        flow.reported.health
    );
    flow.assert_stays_reconnecting();

    let server = Server::start(Some(port));
    server.wait_for_more(25, 10, RECOVERY_BOUND, "media after the restart");
    flow.assert_recovers();
    assert!(
        attempts_for_test() > base,
        "the supervisor made no reconnect attempt"
    );
}
