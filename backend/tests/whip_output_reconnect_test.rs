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
//! process, so it has its own test binary. The two tests read process-wide
//! counters of the reconnect module, so they take turns ([`TURN`]).
//!
//! With the reconnect removed (the supervisor not started, or the session never
//! judged lost) the block never starts a rebuild and a test here fails at "did
//! not start rebuilding"; with a session that is judged lost but not rebuilt
//! properly it fails at "media after the restart" or "the session was not
//! replaced".
//!
//! The buffer counts use `identity` handoffs on the publisher side and a pad
//! probe on the server side: a test counts what crosses a point of the flow,
//! and nothing in the product does.

pub mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::blocks::builtin::webrtc_reconnect::{
    attempts_for_test, losses_for_test, set_timing_for_test, LossCounts,
};
use strom::blocks::builtin::whip::WHIPOutputBuilder;
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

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
        let _ = self.pipeline.set_state(gst::State::Null);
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
        let (audio_from, video_from) = self.received();
        let start = Instant::now();
        loop {
            let (a, v) = self.received();
            if a >= audio_from + audio && v >= video_from + video {
                return start.elapsed();
            }
            assert!(
                start.elapsed() < bound,
                "{}: after {:?} the server has {} audio (from {}) and {} video (from {})",
                what,
                bound,
                a,
                audio_from,
                v,
                video_from
            );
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
        let _ = self.pipeline.set_state(gst::State::Null);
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
