//! `builtin.whep_input` (`whepsrc`) rebuilds a lost session in place (#1356).
//!
//! Strom's own `builtin.whep_output` hosts the WHEP endpoint on localhost, fed
//! by live test sources. A WHEP Input built through its real builder pulls
//! from it. The test stops the server pipeline and starts a new one on the same
//! port, twice in a row, and requires that:
//! - the client pipeline stays PLAYING while the server is down, and neither
//!   output sees EOS;
//! - audio and video arrive at the block's outputs again, within
//!   [`RECOVERY_BOUND`], without the client pipeline being restarted;
//! - the whepsrc of the lost session is NULL and out of the pipeline once it is
//!   replaced (not finalized: upstream keeps the element alive, see
//!   `docs/UPSTREAM_NOTES.md` and the last test here).
//!
//! The leak of failed attempts against a server that is down is measured in
//! `tests/whep_input_failed_attempts_test.rs`, its own test binary.

pub mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_webrtc::WebRTCPeerConnectionState;
use strom::blocks::builtin::get_builder;
use strom::blocks::builtin::whep::input::attempts_for_test;
use strom_types::PropertyValue;

/// Elements this test needs on top of the statically linked WebRTC plugins;
/// the same set `whep_input_video_test.rs` uses, all in the CI package list.
const REQUIRED: &[&str] = &[
    "nicesrc",
    "nicesink",
    "videotestsrc",
    "audiotestsrc",
    "x264enc",
    "avdec_h264",
    "opusenc",
    "opusdec",
    "decodebin",
    "liveadder",
    "tee",
    "appsink",
];

/// Longest time from the server going down to media at the outputs again.
/// The client has to notice (libnice takes about 40 s to report ICE failure
/// with a silent peer), wait one backoff step, and negotiate.
const RECOVERY_BOUND: Duration = Duration::from_secs(120);

/// How long the server stays down before the new one starts, so the client
/// pipeline is observed while it has no session.
const DOWN_TIME: Duration = Duration::from_secs(3);

fn available() -> bool {
    common::init_static_plugins();
    strom::gpu::detect_gpu_capabilities();
    common::plugins_available(REQUIRED)
}

/// A WHEP Output fed by live test sources.
struct Server {
    pipeline: gst::Pipeline,
    port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Server {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/whep/endpoint", self.port)
    }
}

/// Start a server for `endpoint`. With `port`, it listens there instead of on
/// the free port the block picked, so a client can find the restarted server.
fn start_server(endpoint: &str, port: Option<u16>) -> Server {
    let props: HashMap<String, PropertyValue> = [
        (
            "endpoint_id".to_string(),
            PropertyValue::String(endpoint.to_string()),
        ),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(1)),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
    ]
    .into();
    let ctx = common::block::context();
    let built = get_builder("builtin.whep_output")
        .expect("whep_output builder")
        .build("srv", &props, &ctx)
        .expect("WHEP Output builds");
    let mut port_in_use = ctx
        .take_whep_endpoints()
        .first()
        .expect("WHEP Output registers an endpoint")
        .internal_port;

    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);

    if let Some(port) = port {
        let sink = &by_id["srv:whepserversink"];
        let signaller = sink.property::<gst::glib::Object>("signaller");
        signaller.set_property("host-addr", format!("http://127.0.0.1:{}", port));
        port_in_use = port;
    }

    let vsrc = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    let vcaps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", "I420")
                .field("width", 320i32)
                .field("height", 240i32)
                .field("framerate", gst::Fraction::new(30, 1))
                .build(),
        )
        .build()
        .unwrap();
    // H.264 encoded here, constrained baseline with frequent keyframes: what a
    // WebRTC receiver takes, and WHEP Output passes it through.
    let venc = gst::ElementFactory::make("x264enc")
        .property_from_str("tune", "zerolatency")
        .property("key-int-max", 30u32)
        .build()
        .unwrap();
    let hcaps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-h264")
                .field("profile", "constrained-baseline")
                .build(),
        )
        .build()
        .unwrap();
    let asrc = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    pipeline
        .add_many([&vsrc, &vcaps, &venc, &hcaps, &asrc])
        .unwrap();
    gst::Element::link_many([&vsrc, &vcaps, &venc, &hcaps]).unwrap();
    hcaps.link(&by_id["srv:video_queue"]).unwrap();
    asrc.link(&by_id["srv:audio_queue"]).unwrap();
    drop(by_id);

    pipeline
        .set_state(gst::State::Playing)
        .expect("WHEP Output pipeline starts");

    // whepserversink starts its HTTP server only after codec discovery; a
    // client that posts its offer before then is refused.
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::net::TcpStream::connect(("127.0.0.1", port_in_use)).is_err() {
        assert!(
            Instant::now() < deadline,
            "WHEP Output never started serving on port {}",
            port_in_use
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Server {
        pipeline,
        port: port_in_use,
    }
}

/// What one block output has delivered.
#[derive(Default)]
struct Counter {
    buffers: AtomicU64,
    eos: AtomicBool,
}

/// An appsink that counts buffers and notes EOS, with no pad probe: the
/// callbacks are the appsink's own API.
fn counting_sink(counter: &Arc<Counter>) -> gst_app::AppSink {
    let on_sample = Arc::clone(counter);
    let on_eos = Arc::clone(counter);
    gst_app::AppSink::builder()
        .sync(false)
        .callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let _ = sink.pull_sample();
                    on_sample.buffers.fetch_add(1, Ordering::SeqCst);
                    Ok(gst::FlowSuccess::Ok)
                })
                .eos(move |_| {
                    on_eos.eos.store(true, Ordering::SeqCst);
                })
                .build(),
        )
        .build()
}

/// The WHEP Input pipeline under test.
struct Client {
    pipeline: gst::Pipeline,
    audio: Arc<Counter>,
    video: Arc<Counter>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Build the client through the real builder, with both outputs linked. The
/// setup hooks run after linking, as the pipeline manager runs them; they
/// start the reconnect supervisor.
fn build_client(url: &str) -> Client {
    let props: HashMap<String, PropertyValue> = [
        (
            "whep_endpoint".to_string(),
            PropertyValue::String(url.to_string()),
        ),
        (
            "implementation".to_string(),
            PropertyValue::String("whepsrc".to_string()),
        ),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
    ]
    .into();
    let builder = get_builder("builtin.whep_input").expect("whep_input builder");
    let pads = builder
        .get_external_pads(&props)
        .expect("WHEP Input has dynamic pads");
    let video_pad = pads
        .outputs
        .iter()
        .find(|p| p.name == "video_out")
        .expect("video_out is exposed");
    let audio_pad = pads
        .outputs
        .iter()
        .find(|p| p.name == "audio_out")
        .expect("audio_out is exposed");

    let ctx = common::block::context();
    let built = builder
        .build("cli", &props, &ctx)
        .expect("WHEP Input builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);

    let audio = Arc::new(Counter::default());
    let video = Arc::new(Counter::default());
    for (pad, counter) in [(audio_pad, &audio), (video_pad, &video)] {
        let sink = counting_sink(counter);
        pipeline.add(&sink).unwrap();
        by_id[&format!("cli:{}", pad.internal_element_id)]
            .link_pads(
                Some(&pad.internal_pad_name),
                sink.upcast_ref::<gst::Element>(),
                None,
            )
            .expect("link block output");
    }

    common::block::run_setups(&ctx);
    pipeline
        .set_state(gst::State::Playing)
        .expect("WHEP Input pipeline starts");
    // `by_id` and `built` hold the elements strongly; the test must see the
    // old whepsrc go, so neither outlives this function.
    drop(by_id);
    drop(built);
    Client {
        pipeline,
        audio,
        video,
    }
}

impl Client {
    /// Panic if the pipeline left PLAYING or an output saw EOS.
    fn assert_alive(&self, when: &str) {
        assert_eq!(
            self.pipeline.current_state(),
            gst::State::Playing,
            "client pipeline left PLAYING {}",
            when
        );
        assert!(
            !self.audio.eos.load(Ordering::SeqCst),
            "audio_out saw EOS {}",
            when
        );
        assert!(
            !self.video.eos.load(Ordering::SeqCst),
            "video_out saw EOS {}",
            when
        );
    }

    fn whepsrc(&self) -> gst::glib::WeakRef<gst::Element> {
        // The block exposes a stable bin as `cli:whepsrc`; the whepsrc of the
        // current session is its only child.
        let wrapper = self
            .pipeline
            .by_name("cli:whepsrc")
            .expect("the block has a whepsrc bin")
            .downcast::<gst::Bin>()
            .expect("the block's whepsrc is a bin");
        let children = wrapper.children();
        assert_eq!(children.len(), 1, "the bin holds one whepsrc");
        children[0].downgrade()
    }

    /// Wait for the first session's media, without the PLAYING check (the
    /// pipeline is still completing its state change until media flows).
    fn wait_for_first_media(&self, more: (u64, u64), bound: Duration) {
        let start = Instant::now();
        loop {
            let audio = self.audio.buffers.load(Ordering::SeqCst);
            let video = self.video.buffers.load(Ordering::SeqCst);
            if audio >= more.0 && video >= more.1 {
                return;
            }
            assert!(
                start.elapsed() < bound,
                "no first media after {:?}: audio {}, video {}",
                bound,
                audio,
                video
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Wait until both outputs have delivered `audio_more` and `video_more`
    /// buffers beyond `(audio_from, video_from)`, checking the client is alive
    /// all the while. Returns how long it took, or panics at `bound`.
    fn wait_for_media(&self, from: (u64, u64), more: (u64, u64), bound: Duration) -> Duration {
        let start = Instant::now();
        loop {
            self.assert_alive("while waiting for media");
            let audio = self.audio.buffers.load(Ordering::SeqCst);
            let video = self.video.buffers.load(Ordering::SeqCst);
            if audio >= from.0 + more.0 && video >= from.1 + more.1 {
                return start.elapsed();
            }
            assert!(
                start.elapsed() < bound,
                "no media after {:?}: audio {} (from {}), video {} (from {})",
                bound,
                audio,
                from.0,
                video,
                from.1
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[test]
fn whep_input_reconnects_after_the_server_restarts_twice() {
    if !available() {
        return;
    }
    let mut server = start_server("whep-in-reconnect", None);
    let port = server.port;
    let client = build_client(&server.url());

    // Until the first session connects, the live appsinks keep the pipeline
    // in PAUSED (async state change), so PLAYING is asserted only once media
    // has arrived, and from then on for every wait.
    client.wait_for_first_media((25, 5), Duration::from_secs(30));
    client.assert_alive("after the first media");

    // Per restart: (restart, server stop to first new reconnect attempt, if one was
    // seen, server stop to media back).
    let mut figures: Vec<(u32, Option<Duration>, Duration)> = Vec::new();

    for restart in 1..=2u32 {
        let old_whepsrc = client.whepsrc();

        // The server goes away: the client has no session until it notices.
        let lost_at = Instant::now();
        // Detection: the supervisor's attempt counter (process-wide; this test
        // binary has no other WHEP Input) rising above its value at the stop,
        // polled every 10 ms. The counter rises when an attempt starts, i.e.
        // after the supervisor has noticed the loss and waited its first
        // backoff step (1 s on the real schedule).
        let attempts_at_stop = attempts_for_test();
        let detected: Arc<Mutex<Option<Duration>>> = Arc::new(Mutex::new(None));
        let watcher_stop = Arc::new(AtomicBool::new(false));
        let watcher = {
            let detected = Arc::clone(&detected);
            let watcher_stop = Arc::clone(&watcher_stop);
            std::thread::spawn(move || {
                while !watcher_stop.load(Ordering::SeqCst) {
                    if attempts_for_test() > attempts_at_stop {
                        *detected.lock().unwrap() = Some(lost_at.elapsed());
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        drop(server);
        let down_until = Instant::now() + DOWN_TIME;
        while Instant::now() < down_until {
            client.assert_alive("while the server is down");
            std::thread::sleep(Duration::from_millis(100));
        }
        server = start_server("whep-in-reconnect", Some(port));

        let from = (
            client.audio.buffers.load(Ordering::SeqCst),
            client.video.buffers.load(Ordering::SeqCst),
        );
        // Buffers still in flight when the server stopped were counted above;
        // media after the restart adds well over this much.
        let waited = client.wait_for_media(from, (50, 10), RECOVERY_BOUND);
        let media_back = lost_at.elapsed();
        eprintln!(
            "restart {}: media back {:?} after the server stopped ({:?} of it waiting here)",
            restart, media_back, waited
        );
        watcher_stop.store(true, Ordering::SeqCst);
        watcher.join().expect("detection watcher");
        let detection = *detected.lock().unwrap();
        figures.push((restart, detection, media_back));

        // The lost session's whepsrc is NULL and out of the pipeline once
        // replaced. Whether it is also finalized is up to upstream (see the
        // last test here), so a live element is fine if nothing uses it.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match old_whepsrc.upgrade() {
                None => break,
                Some(old) => {
                    let state = old.current_state();
                    let pending = old.pending_state();
                    let parent = old.parent().map(|p| p.name().to_string());
                    if state == gst::State::Null
                        && pending == gst::State::VoidPending
                        && parent.is_none()
                    {
                        break;
                    }
                    if Instant::now() >= deadline {
                        panic!(
                            "the old whepsrc of restart {} is still in use 10 s after the \
                             rebuild (state {:?}/{:?}, parent {:?})",
                            restart, state, pending, parent
                        );
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    client.assert_alive("after two restarts");
    drop(client);
    drop(server);

    // Deliberate failure of this throwaway run: CI prints the figures.
    let mut report = String::from(
        "EVIDENCE #1356 (deliberate panic). Per restart, measured from the moment the test \
         dropped the WHEP server pipeline. 'detection' = time until the reconnect \
         supervisor's attempt counter (attempts_for_test) first rose, polled every 10 ms; \
         the counter rises when an attempt starts, which is after loss detection plus the \
         first backoff step (1 s on the real schedule), so the loss was noticed about 1 s \
         before the figure. 'media back' = time from the same moment until 50 audio and 10 video \
         buffers arrived after the restart (the server was down for 3 s first).\n",
    );
    for (restart, detection, media_back) in &figures {
        report.push_str(&format!(
            "restart {}: detection {:?}, media back {:?}\n",
            restart, detection, media_back
        ));
    }
    panic!("{}", report);
}

/// What is left of an element that should have been finalized, to name what
/// still holds it.
fn describe_holder(weak: &gst::glib::WeakRef<gst::Element>) -> String {
    let Some(element) = weak.upgrade() else {
        return "the element is gone".to_string();
    };
    // The upgrade above holds one reference of its own.
    let ref_count = ref_count_of(&element);
    let mut out = format!(
        "ref_count {} (one is this report), parent {:?}, state {:?}/{:?}",
        ref_count,
        element.parent().map(|p| p.name().to_string()),
        element.current_state(),
        element.pending_state(),
    );
    for pad in element.pads() {
        out.push_str(&format!(
            "\n  pad {} peer {:?}",
            pad.name(),
            pad.peer().map(|p| {
                format!(
                    "{}:{}",
                    p.parent().map(|o| o.name().to_string()).unwrap_or_default(),
                    p.name()
                )
            })
        ));
    }
    if let Ok(bin) = element.clone().downcast::<gst::Bin>() {
        for child in bin.iterate_recurse().into_iter().flatten() {
            if child.name().starts_with("webrtcbin") {
                let count = ref_count_of(&child);
                out.push_str(&format!(
                    "\n  {} ref_count {} (one is the iterator), state {:?}",
                    child.name(),
                    count,
                    child.current_state()
                ));
            }
        }
    }
    out
}

fn ref_count_of(element: &gst::Element) -> u32 {
    use gstreamer::glib::translate::ToGlibPtr;
    let raw: *mut gst::ffi::GstElement = element.to_glib_none().0;
    // A GstElement starts with its GObject.
    unsafe { (*(raw as *mut gstreamer::glib::gobject_ffi::GObject)).ref_count }
}

/// The known-upstream check, with none of Strom's block code: a `whepsrc` set to
/// NULL and removed from its pipeline is not finalized (`docs/UPSTREAM_NOTES.md`,
/// "`whepsrc` ... not finalized after NULL and removal"). This test PASSES while
/// upstream leaks the element and FAILS once upstream finalizes it, so we notice
/// the fix: then the note and the block's handling of the old session can be
/// revisited.
#[test]
fn upstream_a_bare_whepsrc_is_not_finalized_after_null_and_removal() {
    if !available() {
        return;
    }
    let server = start_server("whep-bare-finalize", None);

    let pipeline = gst::Pipeline::new();
    let whepsrc = gst::ElementFactory::make("whepsrc")
        .name("bare_whepsrc")
        .property("whep-endpoint", server.url())
        .build()
        .expect("whepsrc");
    whepsrc.set_property("stun-server", None::<&str>);
    pipeline.add(&whepsrc).unwrap();

    // Every pad the whepsrc adds ends in a fakesink, so the data flows.
    let pipeline_weak = pipeline.downgrade();
    whepsrc.connect_pad_added(move |_src, pad| {
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add(&sink).unwrap();
        sink.sync_state_with_parent().unwrap();
        pad.link(&sink.static_pad("sink").unwrap()).unwrap();
    });

    pipeline
        .set_state(gst::State::Playing)
        .expect("bare pipeline starts");

    // Wait for the session to connect.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !session_connected(&whepsrc) {
        assert!(
            Instant::now() < deadline,
            "the bare whepsrc never connected to the WHEP server"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // A little media, so the session is the working one it is in a flow.
    std::thread::sleep(Duration::from_secs(2));

    let weak = whepsrc.downgrade();
    whepsrc
        .set_state(gst::State::Null)
        .expect("whepsrc to NULL");
    pipeline.remove(&whepsrc).expect("remove the whepsrc");
    drop(whepsrc);

    // Give a finalize 10 s to happen. Upstream not finalizing is the expected
    // result.
    let deadline = Instant::now() + Duration::from_secs(10);
    while weak.upgrade().is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        weak.upgrade().is_some(),
        "a bare whepsrc is now finalized after NULL and removal: upstream fixed the leak. \
         Update the entry in docs/UPSTREAM_NOTES.md and revisit this test and the block's \
         handling of the old session"
    );
    eprintln!(
        "bare whepsrc still alive 10 s after NULL and removal (known upstream):\n{}",
        describe_holder(&weak)
    );

    let _ = pipeline.set_state(gst::State::Null);
    drop(server);
}

/// The webrtcbin inside `element` reports a connected peer connection.
fn session_connected(element: &gst::Element) -> bool {
    let Some(bin) = element.downcast_ref::<gst::Bin>() else {
        return false;
    };
    for child in bin.iterate_recurse().into_iter().flatten() {
        if child.name().starts_with("webrtcbin") && child.has_property("connection-state") {
            let state = child.property::<WebRTCPeerConnectionState>("connection-state");
            return state == WebRTCPeerConnectionState::Connected;
        }
    }
    false
}
