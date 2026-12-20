//! Regression test (#856): the MPEG-TS/SRT input must survive a reconnecting
//! caller whose stream is laid out differently from the previous caller's.
//!
//! With `keep_listening` on, a new caller on the same listener is a program
//! change to the demuxer: it replaces its source pad for a stream whose PID
//! moved. The block claimed each output once, on the first `pad-added`, and
//! never gave it back, so the replacement pad found no free output, stayed
//! unlinked, and the demuxer stopped the whole input with `not-linked`.
//!
//! The two demuxers replace pads in opposite orders — `tsdemux` adds the new
//! pad before removing the old one, `decodebin` removes first — so both modes
//! are driven here.

use crate::common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::mpegtssrt_input::MpegTsSrtInputBuilder;
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;

/// Elements this test needs beyond core GStreamer. Missing on a bare CI image.
const REQUIRED: &[&str] = &[
    "srtsrc",
    "srtsink",
    "tsdemux",
    "mpegtsmux",
    "decodebin",
    "audiotestsrc",
    "audioconvert",
    "audioresample",
    "avenc_aac",
    "avdec_aac",
    "aacparse",
    "fakesink",
];

/// An audio-only SRT caller. `mux_pad` picks the audio PID: `sink_65` is 0x41,
/// `sink_66` is 0x42.
fn caller(port: u16, mux_pad: &str) -> gst::Pipeline {
    let description = format!(
        "mpegtsmux name=m alignment=7 ! srtsink uri=srt://127.0.0.1:{port}?mode=caller \
         latency=20 wait-for-connection=true sync=false \
         audiotestsrc is-live=true samplesperbuffer=1024 ! audio/x-raw,rate=48000,channels=2 \
         ! audioconvert ! avenc_aac ! aacparse ! m.{mux_pad}"
    );
    gst::parse::launch(&description)
        .expect("caller pipeline should parse")
        .downcast::<gst::Pipeline>()
        .expect("parse::launch returns a pipeline")
}

/// How long the whole scenario may take. Every wait in it is bounded to a few seconds, so a run
/// that passes this is stuck in a call that has no bound of its own (a `set_state`, or the block
/// build). Well under the 25 minute job limit, so a hang costs one test and not the job (#1523).
const SCENARIO_TIMEOUT: Duration = Duration::from_secs(60);

/// What the scenario is doing, readable from the test thread while the scenario thread is stuck.
/// Written only between steps, never from a pad probe: the probe keeps to its atomic counter.
struct Progress {
    stage: Mutex<&'static str>,
    buffers: Arc<AtomicU64>,
}

impl Progress {
    fn new() -> Self {
        Self {
            stage: Mutex::new("not started"),
            buffers: Arc::new(AtomicU64::new(0)),
        }
    }

    fn at(&self, stage: &'static str) {
        *self.stage.lock().unwrap() = stage;
    }
}

/// Run caller A on audio PID 0x41, stop it, then run caller B on 0x42. Returns
/// the buffers that reached the block's audio output from A and from B, and
/// the first error the block's pipeline posted.
fn buffers_across_pid_change(decode: bool, progress: &Progress) -> (u64, u64, Option<String>) {
    let instance_id = "tsin";
    let port = common::free_udp_port();

    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    props.insert("decode".to_string(), PropertyValue::Bool(decode));
    props.insert("num_video_tracks".to_string(), PropertyValue::UInt(0));
    props.insert("num_audio_tracks".to_string(), PropertyValue::UInt(1));
    props.insert(
        "srt_uri".to_string(),
        PropertyValue::String(format!("srt://127.0.0.1:{}?mode=listener", port)),
    );
    props.insert("latency".to_string(), PropertyValue::UInt(20));
    props.insert("keep_listening".to_string(), PropertyValue::Bool(true));

    progress.at("building the block");
    let ctx = common::block::context();
    let built = MpegTsSrtInputBuilder
        .build(instance_id, &props, &ctx)
        .expect("mpegts/srt input block builds");

    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);

    let audio_output = by_id
        .get(&format!("{}:audio_output_0", instance_id))
        .expect("block exposes audio_output_0")
        .clone();
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .expect("fakesink");
    pipeline.add(&sink).unwrap();
    audio_output
        .link(&sink)
        .expect("link audio output to fakesink");

    let buffers = progress.buffers.clone();
    let counter = buffers.clone();
    audio_output
        .static_pad("src")
        .expect("identity has a src pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
            counter.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        })
        .expect("probe attaches to the audio output");

    common::block::run_setups(&ctx);

    let bus = pipeline.bus().expect("pipeline has a bus");
    progress.at("block pipeline to PLAYING");
    pipeline
        .set_state(gst::State::Playing)
        .expect("block pipeline goes to PLAYING");
    // Let the listener come up before the first caller dials it.
    progress.at("waiting for the listener to come up");
    let mut error =
        common::bus::first_error(&bus, Duration::from_millis(500)).map(|e| e.to_string());

    let caller_a = caller(port, "sink_65");
    progress.at("caller A to PLAYING");
    caller_a
        .set_state(gst::State::Playing)
        .expect("caller A goes to PLAYING");
    progress.at("waiting for buffers from caller A");
    if error.is_none() {
        error = common::bus::first_error_until(&bus, Duration::from_millis(2500), || {
            buffers.load(Ordering::Relaxed) >= MIN_BUFFERS_FROM_B
        })
        .map(|e| e.to_string());
    }
    progress.at("caller A to NULL");
    let _ = caller_a.set_state(gst::State::Null);
    let from_a = buffers.load(Ordering::Relaxed);

    progress.at("waiting after caller A stopped");
    if error.is_none() {
        error = common::bus::first_error(&bus, Duration::from_millis(700)).map(|e| e.to_string());
    }
    let before_b = buffers.load(Ordering::Relaxed);

    let caller_b = caller(port, "sink_66");
    progress.at("caller B to PLAYING");
    caller_b
        .set_state(gst::State::Playing)
        .expect("caller B goes to PLAYING");
    progress.at("waiting for buffers from caller B");
    let deadline = Instant::now() + Duration::from_secs(3);
    let b_delivered = || buffers.load(Ordering::Relaxed) - before_b >= MIN_BUFFERS_FROM_B;
    if error.is_none() {
        error = common::bus::first_error_until(&bus, Duration::from_secs(3), b_delivered)
            .map(|e| e.to_string());
    }
    while !b_delivered() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let from_b = buffers.load(Ordering::Relaxed) - before_b;

    progress.at("caller B to NULL");
    let _ = caller_b.set_state(gst::State::Null);
    progress.at("block pipeline to NULL");
    let _ = pipeline.set_state(gst::State::Null);

    progress.at("done");
    (from_a, from_b, error)
}

/// Run the scenario on its own thread and wait for it with a bound. On timeout, panic naming the
/// stage it is stuck in. The stuck thread is left behind: it cannot be cancelled, and the test
/// binary exits when the run ends.
fn buffers_across_pid_change_bounded(decode: bool) -> (u64, u64, Option<String>) {
    let mode = if decode { "decode" } else { "passthrough" };
    let progress = Arc::new(Progress::new());
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = {
        let progress = progress.clone();
        std::thread::spawn(move || {
            let _ = tx.send(buffers_across_pid_change(decode, &progress));
        })
    };

    match rx.recv_timeout(SCENARIO_TIMEOUT) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => panic!(
            "{mode}: still in stage \"{}\" after {}s ({} buffer(s) reached the block output); \
             a call with no timeout of its own is stuck (#1523)",
            progress.stage.lock().unwrap(),
            SCENARIO_TIMEOUT.as_secs(),
            progress.buffers.load(Ordering::Relaxed)
        ),
        // The scenario thread panicked before it sent: surface its own message.
        Err(RecvTimeoutError::Disconnected) => match worker.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("{mode}: scenario thread ended without a result"),
        },
    }
}

/// At ~47 AAC frames a second, a working caller B reaches this well inside
/// the three seconds it is given, and the test stops watching once it has.
/// The regression delivers one buffer, then nothing.
const MIN_BUFFERS_FROM_B: u64 = 10;

fn assert_survives_pid_change(decode: bool) {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        eprintln!("skipping: required GStreamer elements are missing");
        return;
    }

    let mode = if decode { "decode" } else { "passthrough" };
    let (from_a, from_b, error) = buffers_across_pid_change_bounded(decode);

    assert!(
        from_a > 0,
        "{mode}: caller A delivered no buffers, so the test proved nothing (error: {error:?})"
    );
    assert!(
        from_b >= MIN_BUFFERS_FROM_B,
        "{mode}: caller B on a new audio PID delivered {from_b} buffer(s) to the block output \
         (caller A delivered {from_a}); the replacement demuxer pad found no free output. \
         First pipeline error: {error:?}"
    );
}

#[test]
#[serial_test::serial(srt)]
fn passthrough_input_survives_a_caller_with_a_different_audio_pid() {
    assert_survives_pid_change(false);
}

#[test]
#[serial_test::serial(srt)]
fn decode_input_survives_a_caller_with_a_different_audio_pid() {
    assert_survives_pid_change(true);
}
