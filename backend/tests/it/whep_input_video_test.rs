//! `builtin.whep_input` video output, end to end over a real WebRTC session.
//!
//! Strom's own `builtin.whep_output` hosts the WHEP endpoint, fed by test
//! sources. A WHEP Input built through its real builder pulls from it on
//! localhost:
//! - with `video_out` linked, decoded frames must arrive there, and the
//!   depayloader must ask for keyframes on loss;
//! - with `video_out` declared but not linked, the video must be discarded
//!   without a decoder ever being created.

use crate::common;
use crate::common::bounded::{run_async_within, stage};
use crate::common::whep_input_flow::WhepInputFlow;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use strom::blocks::builtin::get_builder;
use strom_types::PropertyValue;

/// Elements this test needs on top of the statically linked WebRTC plugins.
/// `nicesrc` comes from gstreamer1.0-nice, `x264enc` from plugins-ugly and
/// `avdec_h264` from gstreamer1.0-libav, all in the CI package list.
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

fn available() -> bool {
    common::init_static_plugins();
    strom::gpu::detect_gpu_capabilities();
    common::plugins_available(REQUIRED)
}

/// A WHEP Output fed by live test sources, serving on its own port.
struct Server {
    pipeline: gst::Pipeline,
    url: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn start_server(endpoint: &str) -> Server {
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
    let port = ctx
        .take_whep_endpoints()
        .first()
        .expect("WHEP Output registers an endpoint")
        .internal_port;

    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);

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
    // Feed H.264 encoded here, so WHEP Output passes it through instead of
    // encoding with whichever encoder the host has (vtenc_h264 on macOS,
    // whose sessions fail to negotiate with whepclientsrc). Constrained
    // baseline, no B-frames, frequent keyframes: what a WebRTC receiver takes.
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

    pipeline
        .set_state(gst::State::Playing)
        .expect("WHEP Output pipeline starts");

    // whepserversink starts its HTTP server only after codec discovery; a
    // client that posts its offer before then is refused and does not retry.
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            Instant::now() < deadline,
            "WHEP Output never started serving on port {}",
            port
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Server {
        pipeline,
        url: format!("http://127.0.0.1:{}/whep/endpoint", port),
    }
}

/// A WHEP Input pulling from `url`, with `num_video_tracks = 1`.
struct Client {
    pipeline: gst::Pipeline,
    by_id: HashMap<String, gst::Element>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Build the client. `link_video` decides whether `video_out` gets a
/// consumer; the setup hooks run after linking, as the pipeline manager runs
/// them.
fn build_client(
    url: &str,
    implementation: &str,
    link_video: bool,
) -> (Client, Option<gst_app::AppSink>) {
    let props: HashMap<String, PropertyValue> = [
        (
            "whep_endpoint".to_string(),
            PropertyValue::String(url.to_string()),
        ),
        (
            "implementation".to_string(),
            PropertyValue::String(implementation.to_string()),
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
        .expect("num_video_tracks = 1 exposes video_out");
    let audio_pad = pads
        .outputs
        .iter()
        .find(|p| p.name == "audio_out")
        .expect("audio_out is always exposed");

    let ctx = common::block::context();
    let built = builder
        .build("cli", &props, &ctx)
        .expect("WHEP Input builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);

    // The audio output always has a consumer, as in a real flow.
    let audio_sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .unwrap();
    pipeline.add(&audio_sink).unwrap();
    by_id[&format!("cli:{}", audio_pad.internal_element_id)]
        .link_pads(Some(&audio_pad.internal_pad_name), &audio_sink, None)
        .expect("link audio_out");

    let appsink = link_video.then(|| {
        let appsink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(1)
            .drop(true)
            .build();
        pipeline.add(&appsink).unwrap();
        by_id[&format!("cli:{}", video_pad.internal_element_id)]
            .link_pads(
                Some(&video_pad.internal_pad_name),
                appsink.upcast_ref::<gst::Element>(),
                None,
            )
            .expect("link video_out");
        appsink
    });

    common::block::run_setups(&ctx);
    pipeline
        .set_state(gst::State::Playing)
        .expect("WHEP Input pipeline starts");
    (Client { pipeline, by_id }, appsink)
}

/// Elements anywhere in the pipeline whose name contains `part`.
fn elements_named(pipeline: &gst::Pipeline, part: &str) -> Vec<gst::Element> {
    pipeline
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter(|e| e.name().contains(part))
        .collect()
}

/// The sticky caps event on `pad`, as text.
fn sticky_caps_text(pad: &gst::Pad) -> String {
    match pad.sticky_event::<gst::event::Caps>(0) {
        Some(event) => format!("sticky caps = {}", event.caps()),
        None => "no sticky caps event".to_string(),
    }
}

/// What a failed wait for decoded video needs to be told apart, as text:
/// for #1338 (typefind: "Could not determine type of stream"), whether the
/// video decodebin's sink pad holds a caps event, what each stream identity's
/// src pad is linked to, and the bus error, if one was collected. Reads pad
/// state only, with no probe and no reference kept past the call. A missing
/// element or pad is reported in the text; this never panics, so the caller's
/// own panic message is never lost to it.
fn video_out_diagnostic(
    pipeline: &gst::Pipeline,
    bus_error: Option<&common::bus::BusError>,
) -> String {
    let mut lines = Vec::new();

    let decodebins = elements_named(pipeline, "video_decodebin");
    if decodebins.is_empty() {
        lines.push("no video_decodebin in the pipeline".to_string());
    }
    for decodebin in &decodebins {
        let sink = match decodebin.static_pad("sink") {
            Some(pad) => sticky_caps_text(&pad),
            None => "has no sink pad".to_string(),
        };
        lines.push(format!("{} sink pad: {}", decodebin.name(), sink));
        if let Ok(bin) = decodebin.clone().downcast::<gst::Bin>() {
            let typefinds = bin
                .iterate_recurse()
                .into_iter()
                .flatten()
                .filter(|e| e.factory().is_some_and(|f| f.name().as_str() == "typefind"));
            for typefind in typefinds {
                let sink = match typefind.static_pad("sink") {
                    Some(pad) => sticky_caps_text(&pad),
                    None => "has no sink pad".to_string(),
                };
                lines.push(format!("{} sink pad: {}", typefind.name(), sink));
            }
        }
    }

    let identities = elements_named(pipeline, "stream_identity");
    if identities.is_empty() {
        lines.push("no stream_identity in the pipeline".to_string());
    }
    for identity in &identities {
        let peer = match identity.static_pad("src") {
            None => "has no src pad".to_string(),
            Some(src) => match src.peer() {
                None => "unlinked".to_string(),
                Some(peer) => format!(
                    "linked to {}:{}",
                    peer.parent()
                        .map(|p| p.name().to_string())
                        .unwrap_or_else(|| "(no parent)".to_string()),
                    peer.name()
                ),
            },
        };
        lines.push(format!("{} src pad: {}", identity.name(), peer));
    }

    match bus_error {
        Some(error) => lines.push(format!("bus error: {}", error)),
        None => lines.push("bus error: none collected".to_string()),
    }
    lines.join("; ")
}

fn linked_video_out_receives_decoded_frames(implementation: &str, endpoint: &str) {
    let server = start_server(endpoint);
    let (client, appsink) = build_client(&server.url, implementation, true);
    let appsink = appsink.expect("video_out linked");

    let sample = appsink
        .try_pull_sample(gst::ClockTime::from_seconds(30))
        .unwrap_or_else(|| {
            let error = client
                .pipeline
                .bus()
                .and_then(|bus| common::bus::first_error(&bus, Duration::from_millis(100)));
            panic!(
                "no decoded video reached video_out within 30 s ({}): {}",
                implementation,
                video_out_diagnostic(&client.pipeline, error.as_ref())
            )
        });
    let caps = sample.caps().expect("sample has caps");
    let name = caps.structure(0).unwrap().name().to_string();
    assert_eq!(
        name, "video/x-raw",
        "video_out must carry decoded video, got {}",
        caps
    );

    let decodebins = elements_named(&client.pipeline, "video_decodebin");
    assert_eq!(
        decodebins.len(),
        1,
        "one video decodebin expected for the one video track"
    );

    // whepsrc hands out RTP, so the depayloader sits in our decodebin and must
    // be set to ask for a keyframe on loss. whepclientsrc may depayload
    // inside itself, where this block does not configure anything.
    if implementation == "whepsrc" {
        let bin = decodebins[0].clone().downcast::<gst::Bin>().unwrap();
        let depays: Vec<gst::Element> = bin
            .iterate_recurse()
            .into_iter()
            .flatten()
            .filter(|e| e.has_property("request-keyframe"))
            .collect();
        assert!(!depays.is_empty(), "no depayloader in the video decodebin");
        for depay in depays {
            assert!(
                depay.property::<bool>("request-keyframe"),
                "{} does not request keyframes on loss",
                depay.name()
            );
        }
    }

    drop(client);
    drop(server);
}

#[test]
#[serial_test::serial(gl)]
fn whepsrc_linked_video_out_receives_decoded_frames() {
    if !available() {
        return;
    }
    linked_video_out_receives_decoded_frames("whepsrc", "whep-in-video-a");
}

#[test]
#[serial_test::serial(gl)]
fn whepclientsrc_linked_video_out_receives_decoded_frames() {
    if !available() {
        return;
    }
    linked_video_out_receives_decoded_frames("whepclientsrc", "whep-in-video-b");
}

/// How many fresh flows each implementation connects (the repeat rule for
/// WHEP tests in `CLAUDE.md`).
const FIRST_CONNECTIONS: usize = 30;

/// #1990: in a flow built as `start_flow` builds one, picture and sound arrive
/// on the first connection, and no auto-tee takes a pad from the block. The
/// tests above install the block into a bare pipeline, which has no flow pad
/// handler to race with.
fn flow_first_connection_delivers_media(implementation: &'static str, endpoint: &'static str) {
    if !available() || !common::plugins_available(&[implementation]) {
        return;
    }
    run_async_within(Duration::from_secs(300), move || async move {
        let server = start_server(endpoint);
        for cycle in 1..=FIRST_CONNECTIONS {
            stage(format!("first connection of fresh flow {cycle}"));
            let flow = WhepInputFlow::start(&server.url, implementation);
            if let Err(report) = flow.wait_for_media((0, 0), (5, 5), Duration::from_secs(20)) {
                panic!("{implementation}, fresh flow {cycle}: {report}");
            }
            assert_eq!(
                flow.auto_tees(),
                Vec::<String>::new(),
                "{implementation}, fresh flow {cycle}"
            );
        }
        drop(server);
    });
}

#[test]
#[serial_test::serial(gl)]
fn whepsrc_in_a_flow_delivers_media_on_the_first_connection() {
    flow_first_connection_delivers_media("whepsrc", "whep-in-flow-a");
}

#[test]
#[serial_test::serial(gl)]
fn whepclientsrc_in_a_flow_delivers_media_on_the_first_connection() {
    flow_first_connection_delivers_media("whepclientsrc", "whep-in-flow-b");
}

/// The diagnostic that a failed wait prints (#1338) must run on a live WHEP
/// Input and say what it reports: the decodebin's sink caps and the peer of
/// the stream identity. The flake itself does not happen in CI, so this proves
/// the path, not the cause.
#[test]
#[serial_test::serial(gl)]
fn video_out_diagnostic_reports_caps_and_peer() {
    if !available() {
        return;
    }
    let server = start_server("whep-in-video-d");
    let (client, appsink) = build_client(&server.url, "whepclientsrc", true);
    let appsink = appsink.expect("video_out linked");
    appsink
        .try_pull_sample(gst::ClockTime::from_seconds(30))
        .expect("decoded video reaches video_out");

    let text = video_out_diagnostic(&client.pipeline, None);
    assert!(
        text.contains("video_decodebin") && text.contains("sink pad: sticky caps = "),
        "decodebin sink caps missing from the diagnostic: {}",
        text
    );
    // The audio stream has an identity too; one of them feeds the decodebin.
    assert!(
        text.split("; ").any(|line| {
            line.contains("stream_identity")
                && line.contains("src pad: linked to ")
                && line.contains(":video_decodebin_")
        }),
        "no identity is reported as feeding the decodebin: {}",
        text
    );
    assert!(
        text.contains("bus error: none collected"),
        "no bus error was passed: {}",
        text
    );

    let error = common::bus::BusError {
        source: "probe".to_string(),
        message: "synthetic".to_string(),
        debug: None,
    };
    let with_error = video_out_diagnostic(&client.pipeline, Some(&error));
    assert!(
        with_error.contains("bus error: probe: synthetic"),
        "bus error missing from the diagnostic: {}",
        with_error
    );

    drop(client);
    drop(server);
}

/// A declared but unlinked `video_out` keeps today's behaviour: the video
/// track reaches a fakesink and nothing decodes it.
#[test]
#[serial_test::serial(gl)]
fn unlinked_video_out_is_discarded_undecoded() {
    if !available() {
        return;
    }
    let server = start_server("whep-in-video-c");
    let (client, _) = build_client(&server.url, "whepsrc", false);

    // Wait for video to reach the discard sink, which proves the session is
    // up and the video track was routed.
    let deadline = Instant::now() + Duration::from_secs(30);
    let discarded = Arc::new(AtomicU64::new(0));
    let probed = AtomicBool::new(false);
    while discarded.load(Ordering::Relaxed) == 0 {
        assert!(
            Instant::now() < deadline,
            "no video reached the discard fakesink within 30 s: {:?}",
            common::bus::first_error(&client.pipeline.bus().unwrap(), Duration::from_millis(100))
        );
        if !probed.load(Ordering::Relaxed) {
            if let Some(sink) = elements_named(&client.pipeline, "video_fakesink")
                .into_iter()
                .next()
            {
                let count = discarded.clone();
                sink.static_pad("sink").unwrap().add_probe(
                    gst::PadProbeType::BUFFER,
                    move |_, _| {
                        count.fetch_add(1, Ordering::Relaxed);
                        gst::PadProbeReturn::Remove
                    },
                );
                probed.store(true, Ordering::Relaxed);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    assert!(
        elements_named(&client.pipeline, "video_decodebin").is_empty(),
        "an unlinked video_out must not create a video decoder"
    );
    assert!(
        video_out_diagnostic(&client.pipeline, None).contains("no video_decodebin in the pipeline"),
        "the diagnostic must say when there is no decodebin"
    );
    assert!(
        client.by_id["cli:video_selector_0"].sink_pads().is_empty(),
        "nothing should feed the unlinked video_out"
    );

    drop(client);
    drop(server);
}

/// Wiring guard for #953: the WHEP Input built with `whepclientsrc` must drive
/// a WebRTC session it removes from itself above NULL down to NULL, and must
/// leave every other removed child alone (`strom::gst::orphan_guard`).
///
/// webrtcsrc's own task removes each session bin from a thread of its own, a race
/// this test cannot force. It checks the wiring instead, on the real block and
/// without starting a pipeline or touching the network: a plain bin holding a
/// `webrtcbin`, the shape webrtcsrc removes, is taken to READY and removed from
/// the `whepclientsrc` bin, and must end at NULL. Without the
/// `orphan_guard::install_for_webrtc_sessions` call in `build_whepclientsrc` it
/// stays at READY. A `fakesink` removed the same way is not a session and must be
/// left as it was: the guard that failed in #1320 acted on every removed child.
///
/// The NULL transition runs on another thread by design, so the test polls for
/// it. The whole test runs under a watchdog: it fails with a message, and never
/// hangs the `it` binary.
#[test]
#[serial_test::serial(gl)]
fn whepclientsrc_bin_drives_a_removed_session_to_null() {
    if !available() || !common::plugins_available(&["webrtcbin"]) {
        return;
    }

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        removed_session_is_driven_to_null();
        let _ = done_tx.send(());
    });
    match done_rx.recv_timeout(Duration::from_secs(60)) {
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("removed-session test did not finish within 60 s: a state change is stuck")
        }
        Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => worker
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
    }
}

fn removed_session_is_driven_to_null() {
    let props: HashMap<String, PropertyValue> = [
        (
            "whep_endpoint".to_string(),
            PropertyValue::String("http://192.0.2.1:9/whep/endpoint".to_string()),
        ),
        (
            "implementation".to_string(),
            PropertyValue::String("whepclientsrc".to_string()),
        ),
    ]
    .into();
    let ctx = common::block::context();
    let built = get_builder("builtin.whep_input")
        .expect("whep_input builder")
        .build("cli", &props, &ctx)
        .expect("WHEP Input builds");
    // The block exposes a stable bin under that id (so a lost session can be
    // replaced, #1358); the session whepclientsrc is its only child.
    let bin = built
        .elements
        .iter()
        .find(|(id, _)| id == "cli:whepclientsrc")
        .map(|(_, e)| e.clone())
        .expect("the block has a whepclientsrc")
        .downcast::<gst::Bin>()
        .expect("the block's whepclientsrc is a bin")
        .children()
        .into_iter()
        .find(|c| c.factory().is_some_and(|f| f.name() == "whepclientsrc"))
        .expect("the bin holds a whepclientsrc")
        .downcast::<gst::Bin>()
        .expect("whepclientsrc is a bin");

    // A session as webrtcsrc builds it: a plain bin holding a webrtcbin.
    let session = gst::Bin::builder().name("orphan-guard-session").build();
    let webrtcbin = gst::ElementFactory::make("webrtcbin")
        .build()
        .expect("webrtcbin is part of the WebRTC plugins");
    session.add(&webrtcbin).unwrap();
    // Not a session: no webrtcbin inside.
    let other = gst::Bin::builder().name("orphan-guard-other").build();
    let sink = gst::ElementFactory::make("fakesink")
        .build()
        .expect("fakesink is part of gstreamer core");
    other.add(&sink).unwrap();

    for child in [&session, &other] {
        bin.add(child).unwrap();
        child
            .set_state(gst::State::Ready)
            .expect("child reaches READY");
        assert_eq!(child.current_state(), gst::State::Ready);
        bin.remove(child).unwrap();
    }

    // The lock is taken on the removing thread, so these do not wait.
    assert!(
        session.is_locked_state(),
        "removed session was not caught: orphan_guard::install_for_webrtc_sessions \
         is missing from build_whepclientsrc"
    );
    assert!(
        !other.is_locked_state(),
        "a removed child that is not a WebRTC session was locked by the guard"
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    while session.current_state() != gst::State::Null {
        assert!(
            Instant::now() < deadline,
            "removed session left in {:?}, not driven to NULL within 20 s",
            session.current_state()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        other.current_state(),
        gst::State::Ready,
        "a removed child that is not a WebRTC session was moved by the guard"
    );

    let _ = other.set_state(gst::State::Null);
    let _ = session.set_state(gst::State::Null);
}
