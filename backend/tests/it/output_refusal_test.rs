//! A refused input must fail the flow with the block's own reason (#840).
//!
//! Output blocks decide what to do with a stream in a caps probe on their input
//! `identity`. Before #840 a refusal was a log line: the input's src pad was
//! left unlinked, so upstream went `not-linked` and the flow's only error was
//! the source's `Internal data stream error`, or, where the block also dropped
//! the buffers (the recorder), there was no error at all and the track was
//! simply missing from the recording.
//!
//! Each test builds the real block, feeds it something it refuses, and asserts
//! on the bus: an error posted by the block's input that names the fix, and no
//! error from the test source. Reverting the fix fails both halves.
//!
//! RTMP is covered in `rtmp_output_pipeline_test.rs`, which keeps its sink out
//! of the pipeline for reasons explained there. TAMS Output is not covered: its
//! builder needs a TAMS server to register the flow with.

use crate::common;

use common::bus::BusError;
use std::collections::HashMap;
use std::time::Duration;
use strom::blocks::builtin::mpegtssrt::MpegTsSrtOutputBuilder;
use strom::blocks::builtin::recorder::RecorderBuilder;
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use strom::blocks::builtin::audio_bridge::AudioBridgeOutputBuilder;

/// Elements this file needs beyond core GStreamer. Missing on a bare CI image.
const REQUIRED: &[&str] = &[
    "videotestsrc",
    "audiotestsrc",
    "audioconvert",
    "capsfilter",
    "mpegtsmux",
    "srtsink",
    "splitmuxsink",
    "mp4mux",
];

/// The name every test source gets, so its errors can be told from the block's.
const TEST_SOURCE: &str = "test_source";

/// What to feed the block's input.
#[derive(Clone, Copy)]
enum Feed {
    RawVideo,
    RawAudio,
    /// AAC-shaped caps on a source that sends one empty buffer, enough to
    /// carry the Caps event.
    EncodedAudio,
}

/// Build `builder`'s block, feed `feed` into the element named `input`, run it
/// briefly and return every error the bus carried.
///
/// Applies the block's internal links and element-setup hooks the way the
/// pipeline manager does, so the probe under test runs in the graph that ships.
fn errors_after_feeding<B: BlockBuilder>(
    builder: B,
    instance: &str,
    props: HashMap<String, PropertyValue>,
    input: &str,
    feed: Feed,
) -> Vec<BusError> {
    let ctx = common::block::context();
    let built = builder.build(instance, &props, &ctx).expect("block builds");

    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);

    let input_id = format!("{}:{}", instance, input);
    let input_element = by_id
        .get(&input_id)
        .unwrap_or_else(|| panic!("block builds {}", input_id))
        .clone();
    let mut late_caps = None;
    let (src, caps) = match feed {
        Feed::EncodedAudio => {
            let src = gst_app::AppSrc::builder()
                .name(TEST_SOURCE)
                .is_live(true)
                .format(gst::Format::Time)
                .build();
            let caps = gst::Caps::builder("audio/mpeg")
                .field("mpegversion", 4i32)
                .field("stream-format", "raw")
                .field("rate", 48_000i32)
                .field("channels", 2i32)
                .build();
            // Caps go on after linking, as a demuxer's pad gets them: the
            // block's internal audioconvert would refuse them at link time.
            late_caps = Some((src.clone(), caps));
            (src.upcast::<gst::Element>(), gst::Caps::new_any())
        }
        Feed::RawVideo => (
            gst::ElementFactory::make("videotestsrc")
                .name(TEST_SOURCE)
                .property("num-buffers", 60i32)
                .property("is-live", true)
                .build()
                .expect("videotestsrc"),
            gst::Caps::builder("video/x-raw")
                .field("width", 320i32)
                .field("height", 240i32)
                .field("framerate", gst::Fraction::new(25, 1))
                .build(),
        ),
        Feed::RawAudio => (
            gst::ElementFactory::make("audiotestsrc")
                .name(TEST_SOURCE)
                .property("num-buffers", 60i32)
                .property("is-live", true)
                .build()
                .expect("audiotestsrc"),
            gst::Caps::builder("audio/x-raw").build(),
        ),
    };
    let filter = gst::ElementFactory::make("capsfilter")
        .property("caps", caps)
        .build()
        .expect("capsfilter");
    pipeline.add_many([&src, &filter]).expect("add source");
    gst::Element::link_many([&src, &filter, &input_element]).expect("link source to block");

    if let Some((appsrc, caps)) = late_caps {
        appsrc.set_caps(Some(&caps));
        let _ = appsrc.push_buffer(gst::Buffer::from_slice([0u8; 16]));
    }
    common::block::run_setups(&ctx);

    let bus = pipeline.bus().expect("pipeline bus");
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline goes to PLAYING");

    // Long enough for the source to have run into an unlinked pad many times
    // over, if nothing stopped it: 60 buffers is under three seconds at 25 fps.
    let errors = common::bus::collect_errors(&bus, Duration::from_secs(4));
    let _ = pipeline.set_state(gst::State::Null);
    errors
}

/// The refusal must come from the block's input and name the fix, and nothing
/// may follow it from upstream.
fn assert_refused_by_block(errors: &[BusError], input_id: &str, names_fix: &str) {
    let from_block: Vec<&BusError> = errors.iter().filter(|e| e.source == input_id).collect();
    assert_eq!(
        from_block.len(),
        1,
        "expected exactly one error from {}, got: {:?}",
        input_id,
        errors
    );
    assert!(
        from_block[0].message.contains(names_fix),
        "the refusal must name {}: {:?}",
        names_fix,
        from_block[0]
    );
    assert!(
        !errors.iter().any(|e| e.source == TEST_SOURCE),
        "the refused stream must be silenced, or upstream's not-linked error replaces \
         the block's reason as the flow's error: {:?}",
        errors
    );
}

fn mpegtssrt_props() -> HashMap<String, PropertyValue> {
    let mut props = HashMap::new();
    props.insert("num_video_tracks".to_string(), PropertyValue::UInt(1));
    props.insert("num_audio_tracks".to_string(), PropertyValue::UInt(0));
    // A listener nothing connects to; wait_for_connection=false keeps srtsink
    // from blocking.
    props.insert(
        "srt_uri".to_string(),
        PropertyValue::String(format!(
            "srt://127.0.0.1:{}?mode=listener",
            common::listener_port()
        )),
    );
    props.insert(
        "wait_for_connection".to_string(),
        PropertyValue::Bool(false),
    );
    props
}

fn recorder_props(media_root: &std::path::Path) -> HashMap<String, PropertyValue> {
    let mut props = HashMap::new();
    props.insert(
        "container".to_string(),
        PropertyValue::String("mp4".to_string()),
    );
    props.insert("num_video_tracks".to_string(), PropertyValue::UInt(1));
    props.insert("num_audio_tracks".to_string(), PropertyValue::UInt(1));
    props.insert(
        "output_dir".to_string(),
        PropertyValue::String("recordings".to_string()),
    );
    props.insert(
        "_media_path".to_string(),
        PropertyValue::String(media_root.to_string_lossy().to_string()),
    );
    props
}

fn audio_bridge_props(channel: &str) -> HashMap<String, PropertyValue> {
    let mut props = HashMap::new();
    props.insert(
        "channel".to_string(),
        PropertyValue::String(channel.to_string()),
    );
    props
}

fn scratch_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "strom-output-refusal-{}-{}",
        name,
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

#[test]
#[serial_test::serial(srt)]
fn mpegtssrt_output_refuses_raw_video_by_failing_the_flow() {
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let errors = errors_after_feeding(
        MpegTsSrtOutputBuilder,
        "tsout",
        mpegtssrt_props(),
        "video_input",
        Feed::RawVideo,
    );
    assert_refused_by_block(&errors, "tsout:video_input", "builtin.videoenc");
}

#[test]
fn recorder_refuses_raw_video_by_failing_the_flow() {
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let dir = scratch_dir("video");
    let errors = errors_after_feeding(
        RecorderBuilder,
        "rec",
        recorder_props(&dir),
        "video_input_0",
        Feed::RawVideo,
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_refused_by_block(&errors, "rec:video_input_0", "builtin.videoenc");
}

#[test]
fn recorder_refuses_raw_audio_by_failing_the_flow() {
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let dir = scratch_dir("audio");
    let errors = errors_after_feeding(
        RecorderBuilder,
        "rec",
        recorder_props(&dir),
        "audio_input_0",
        Feed::RawAudio,
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert_refused_by_block(&errors, "rec:audio_input_0", "builtin.audioenc");
}

#[cfg(feature = "efp")]
#[test]
#[serial_test::serial(srt)]
fn efpsrt_output_refuses_raw_video_by_failing_the_flow() {
    use strom::blocks::builtin::efpsrt::EfpSrtOutputBuilder;
    if !common::plugins_available(REQUIRED) {
        return;
    }
    // efpmux is a Rust plugin linked into Strom, not installed system-wide, so
    // it has to be registered before the block can make one.
    common::init_static_plugins();
    let mut props = mpegtssrt_props();
    props.insert("num_data_tracks".to_string(), PropertyValue::UInt(0));
    let errors = errors_after_feeding(
        EfpSrtOutputBuilder,
        "efpout",
        props,
        "video_input",
        Feed::RawVideo,
    );
    assert_refused_by_block(&errors, "efpout:video_input", "builtin.videoenc");
}

#[test]
fn audio_bridge_output_takes_raw_audio_without_error() {
    if !common::plugins_available(&["audioconvert", "audioresample", "capsfilter", "identity"]) {
        return;
    }
    let errors = errors_after_feeding(
        AudioBridgeOutputBuilder,
        "bridge_out",
        audio_bridge_props("refusal-test-raw"),
        "input",
        Feed::RawAudio,
    );
    assert!(errors.is_empty(), "raw audio must flow: {:?}", errors);
}

#[test]
fn audio_bridge_output_refuses_encoded_audio_by_failing_the_flow() {
    if !common::plugins_available(&["audioconvert", "audioresample", "capsfilter", "identity"]) {
        return;
    }
    let errors = errors_after_feeding(
        AudioBridgeOutputBuilder,
        "bridge_out",
        audio_bridge_props("refusal-test-encoded"),
        "input",
        Feed::EncodedAudio,
    );
    assert_refused_by_block(&errors, "bridge_out:input", "raw audio");
}

/// A refusal must not outlive the encoded caps that caused it: when raw audio
/// replaces them on the same pad, the block has to carry it. Counts buffers
/// leaving the input `identity`, which is where a refusal drops them.
#[test]
fn audio_bridge_output_carries_raw_audio_that_follows_a_refusal() {
    if !common::plugins_available(&["audioconvert", "audioresample", "capsfilter", "identity"]) {
        return;
    }
    let ctx = common::block::context();
    let built = AudioBridgeOutputBuilder
        .build(
            "bridge_out",
            &audio_bridge_props("refusal-test-recover"),
            &ctx,
        )
        .expect("block builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);
    let input = by_id.get("bridge_out:input").expect("input").clone();

    let src = gst_app::AppSrc::builder()
        .name(TEST_SOURCE)
        .is_live(true)
        .format(gst::Format::Time)
        .build();
    pipeline.add(&src).expect("add source");
    src.link(&input).expect("link source to block");
    common::block::run_setups(&ctx);

    let passed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = passed.clone();
    input.static_pad("src").expect("input src pad").add_probe(
        gst::PadProbeType::BUFFER,
        move |_, _| {
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        },
    );

    let bus = pipeline.bus().expect("pipeline bus");
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline goes to PLAYING");

    src.set_caps(Some(
        &gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("stream-format", "raw")
            .field("rate", 48_000i32)
            .field("channels", 2i32)
            .build(),
    ));
    let _ = src.push_buffer(gst::Buffer::from_slice([0u8; 16]));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        passed.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "the refused stream must be dropped"
    );

    src.set_caps(Some(
        &gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .field("rate", 48_000i32)
            .field("channels", 2i32)
            .build(),
    ));
    for i in 0..20u64 {
        let mut buffer = gst::Buffer::from_slice(vec![0u8; 960 * 2 * 4]);
        buffer
            .get_mut()
            .expect("unshared buffer")
            .set_pts(gst::ClockTime::from_mseconds(i * 20));
        let _ = src.push_buffer(buffer);
    }
    let errors = common::bus::collect_errors(&bus, Duration::from_secs(1));
    let _ = pipeline.set_state(gst::State::Null);

    assert!(
        passed.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "raw audio after a refusal must flow; errors: {:?}",
        errors
    );
}
