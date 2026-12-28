//! Regression tests for the TAMS Output block, built through the real
//! `TamsOutputBuilder` and fed from test sources the way a flow would feed it.
//!
//! - `idle_input`: an unfed TAMS Output must not hold the pipeline short of
//!   PLAYING, and one that gets data must still write segments.
//! - `shared_timeline`: two TAMS Outputs in one pipeline place the same buffer at
//!   the same TAI, even when one of them gets its data later (#966).
//! - `retention`: `retention_s` deletes the flow's segments behind the window
//!   through the store's index.
//!
//! Except in `shared_timeline` (which runs a stub gateway), the gateway URL
//! points at a closed local port. The block registers its flow
//! and uploads lazily, so building and running it needs no TAMS server; failed
//! uploads leave the segment files on disk, where these tests read them.

use crate::common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use strom::blocks::builtin::tams_output::TamsOutputBuilder;
use strom::blocks::builtin::videoenc::VideoEncBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom::events::EventBroadcaster;
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;

/// Elements these tests need beyond core GStreamer. Missing on a bare CI image.
const REQUIRED: &[&str] = &[
    "appsink",
    "filesink",
    "mpegtsmux",
    "aacparse",
    "avenc_aac",
    "audiotestsrc",
    "audioconvert",
    "audioresample",
    "appsrc",
    "identity",
];

/// Nothing listens here, so every upload fails and the segments stay on disk.
const UNREACHABLE_GATEWAY: &str = "http://127.0.0.1:9";

fn plugins_available() -> bool {
    common::plugins_available(REQUIRED)
}

/// A TAMS Output block built through the real builder and added to a pipeline.
struct TamsOutput {
    instance_id: String,
    /// The `gateway_url` it was built with: its segment directory depends on it.
    gateway_url: String,
    /// Holds the element-setup hooks; see [`TamsOutput::run_setups`].
    ctx: BlockBuildContext,
    elements: HashMap<String, gst::Element>,
}

impl TamsOutput {
    /// The block element with the internal id `name`, e.g. `audio_input_0`.
    fn input(&self, name: &str) -> gst::Element {
        self.elements
            .get(&format!("{}:{}", self.instance_id, name))
            .cloned()
            .unwrap_or_else(|| panic!("TAMS Output {} exposes no {}", self.instance_id, name))
    }

    /// Run the element-setup hooks, as the pipeline manager does before PLAYING.
    /// They start the uploader, which needs a Tokio runtime to spawn on.
    fn run_setups(&self, runtime: &tokio::runtime::Runtime) {
        self.run_setups_in_flow(runtime, uuid::Uuid::new_v4());
    }

    /// Run the element-setup hooks as part of the Strom flow `flow_id`. Blocks of
    /// one pipeline share a flow id.
    fn run_setups_in_flow(&self, runtime: &tokio::runtime::Runtime, flow_id: uuid::Uuid) {
        let _guard = runtime.enter();
        for setup in self.ctx.take_element_setups() {
            setup(flow_id, EventBroadcaster::with_capacity(16));
        }
    }

    /// The directory the block writes its MPEG-TS segments to.
    fn segment_dir(&self) -> PathBuf {
        strom::blocks::builtin::tams_output::segment_dir(
            &self.gateway_url,
            &self.instance_id,
            "mux",
        )
    }

    /// Drop the block's elements but keep its segment directory, so the
    /// pipeline can be finalized and the uploader flushes the last segment.
    fn release_elements(&mut self) {
        self.elements.clear();
    }

    /// The segment files written so far.
    fn segments(&self) -> Vec<PathBuf> {
        segment_files(&self.segment_dir())
    }
}

impl Drop for TamsOutput {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.segment_dir());
    }
}

fn segment_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name().is_some_and(|n| {
                        let n = n.to_string_lossy();
                        n.starts_with("seg_") && n.ends_with(".ts")
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

fn total_bytes(files: &[PathBuf]) -> u64 {
    files
        .iter()
        .filter_map(|p| p.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Build an audio-only MPEG-TS TAMS Output, add it to `pipeline`, and make the
/// links it declares, as the pipeline manager would. The instance id is unique
/// per call, so parallel tests never share a segment directory.
fn add_tams_output(pipeline: &gst::Pipeline, name: &str) -> TamsOutput {
    add_tams_output_to(pipeline, name, UNREACHABLE_GATEWAY, 2)
}

fn add_tams_output_to(
    pipeline: &gst::Pipeline,
    name: &str,
    gateway_url: &str,
    segment_secs: u64,
) -> TamsOutput {
    add_tams_output_with(pipeline, name, gateway_url, segment_secs, false)
}

/// As [`add_tams_output_to`], with one video track instead of one audio track
/// when `video` is set.
fn add_tams_output_with(
    pipeline: &gst::Pipeline,
    name: &str,
    gateway_url: &str,
    segment_secs: u64,
    video: bool,
) -> TamsOutput {
    add_tams_output_segment(
        pipeline,
        name,
        gateway_url,
        ("segment_duration_ms", segment_secs * 1000),
        video,
    )
}

/// As [`add_tams_output_with`], with the segment length given as a property
/// name and value (`segment_duration_ms`).
fn add_tams_output_segment(
    pipeline: &gst::Pipeline,
    name: &str,
    gateway_url: &str,
    segment: (&str, u64),
    video: bool,
) -> TamsOutput {
    add_tams_output_props(
        pipeline,
        name,
        &[
            ("gateway_url", PropertyValue::String(gateway_url.into())),
            (segment.0, PropertyValue::UInt(segment.1)),
            ("container", PropertyValue::String("mpegts".into())),
            ("num_video_tracks", PropertyValue::UInt(video as u64)),
            ("num_audio_tracks", PropertyValue::UInt(!video as u64)),
        ],
    )
}

/// Build a TAMS Output with the given properties, add it to `pipeline` and
/// make the links it declares.
fn add_tams_output_props(
    pipeline: &gst::Pipeline,
    name: &str,
    props: &[(&str, PropertyValue)],
) -> TamsOutput {
    let instance_id = format!("{}_{}", name, uuid::Uuid::new_v4().simple());
    let properties: HashMap<String, PropertyValue> = props
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();

    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let built = TamsOutputBuilder
        .build(&instance_id, &properties, &ctx)
        .expect("TAMS Output block builds");

    let mut elements = HashMap::new();
    for (id, element) in &built.elements {
        pipeline.add(element).expect("add block element");
        elements.insert(id.clone(), element.clone());
    }
    for (from, to) in &built.internal_links {
        let src = pipeline
            .by_name(&from.element_id)
            .expect("internal link source element is in the pipeline");
        let dst = pipeline
            .by_name(&to.element_id)
            .expect("internal link sink element is in the pipeline");
        src.link_pads(from.pad_name.as_deref(), &dst, to.pad_name.as_deref())
            .expect("internal TAMS Output link");
    }

    let gateway_url = match properties.get("gateway_url") {
        Some(PropertyValue::String(g)) => g.clone(),
        _ => String::new(),
    };
    TamsOutput {
        instance_id,
        gateway_url,
        ctx,
        elements,
    }
}

/// Live AAC from `audiotestsrc` into `target`. `num_buffers` of -1 runs until
/// the pipeline stops.
fn feed_audio(pipeline: &gst::Pipeline, target: &gst::Element, num_buffers: i32) {
    let src = gst::ElementFactory::make("audiotestsrc")
        .property("num-buffers", num_buffers)
        .property("is-live", true)
        .build()
        .expect("audiotestsrc");
    let conv = gst::ElementFactory::make("audioconvert").build().unwrap();
    let resample = gst::ElementFactory::make("audioresample").build().unwrap();
    let enc = gst::ElementFactory::make("avenc_aac")
        .build()
        .expect("avenc_aac");

    pipeline.add_many([&src, &conv, &resample, &enc]).unwrap();
    gst::Element::link_many([&src, &conv, &resample, &enc, target]).unwrap();
}

/// An input that stays connected but never carries data, like an Audio
/// Encoder behind an empty mixer channel's direct out.
fn feed_nothing(pipeline: &gst::Pipeline, target: &gst::Element) -> gst::Element {
    let src = gst::ElementFactory::make("appsrc")
        .property("is-live", true)
        .property_from_str("format", "time")
        .build()
        .expect("appsrc");
    pipeline.add(&src).unwrap();
    src.link(target)
        .expect("link silent source into TAMS Output");
    src
}

/// Wait up to `timeout` for EOS on the pipeline bus. Panics on a pipeline
/// error; returns false if the time runs out first.
fn wait_for_eos(pipeline: &gst::Pipeline, timeout: Duration) -> bool {
    let bus = pipeline.bus().expect("pipeline has a bus");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Eos(_) => return true,
            gst::MessageView::Error(err) => panic!(
                "pipeline error from {:?}: {} ({:?})",
                err.src().map(|s| s.path_string()),
                err.error(),
                err.debug()
            ),
            _ => {}
        }
    }
    false
}

/// The first error on the bus, if any, as "<source>: <message>".
fn bus_error(pipeline: &gst::Pipeline) -> Option<String> {
    let bus = pipeline.bus().expect("pipeline has a bus");
    while let Some(msg) = bus.pop() {
        if let gst::MessageView::Error(err) = msg.view() {
            return Some(format!(
                "{:?}: {} ({:?})",
                err.src().map(|s| s.path_string()),
                err.error(),
                err.debug()
            ));
        }
    }
    None
}

/// A pipeline that reads `path` with a `filesrc` named `src` and continues with `tail`.
///
/// The location is set as a property, never put in the launch string: a Windows
/// path (backslashes, a drive colon) does not survive the launch-string parser.
fn file_pipeline(path: &Path, tail: &str) -> gst::Pipeline {
    let pipeline = gst::parse::launch(&format!("filesrc name=src ! {tail}"))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    pipeline
        .by_name("src")
        .unwrap()
        .set_property("location", path.to_str().unwrap());
    pipeline
}

/// Set `pipeline` to Playing. If that fails, stop it and panic with the bus error.
fn play_or_panic(pipeline: &gst::Pipeline) {
    if pipeline.set_state(gst::State::Playing).is_err() {
        let cause = bus_error(pipeline).unwrap_or_else(|| "no error on the bus".to_string());
        let _ = pipeline.set_state(gst::State::Null);
        panic!("pipeline did not reach Playing: {}", cause);
    }
}

/// x264 with a GOP of 25 and B-frames (two per GOP gap, always used), at low
/// latency otherwise: the segmenter routes buffers and takes where media
/// ends from PTS, which B-frames reorder (see the repo rule on tests that
/// read video timestamps). `tune=zerolatency` makes no B-frames.
fn x264_with_bframes() -> gst::Element {
    gst::ElementFactory::make("x264enc")
        .property("key-int-max", 25u32)
        .property("bframes", 2u32)
        .property("b-adapt", false)
        .property("rc-lookahead", 2i32)
        .property("sync-lookahead", 0i32)
        .property("sliced-threads", true)
        .property_from_str("tune", "fastdecode")
        .property_from_str("speed-preset", "ultrafast")
        .build()
        .unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// A `splitmuxsink` only completes READY->PAUSED once it has prerolled a
/// buffer, so a TAMS Output whose input carries no data holds the whole
/// pipeline short of PLAYING, and the flow reports PAUSED for as long as the
/// input stays empty.
///
/// The two tests are a pair: one asserts an input with no data does not block
/// PLAYING, the other that the block still writes segments once data arrives.
/// Keeping the sink locked for good would satisfy the first and break the second.
mod idle_input {
    use super::*;

    /// One TAMS Output with data, one without: the pipeline must reach PLAYING,
    /// and the one with data must write a segment.
    #[test]
    fn tams_output_without_data_does_not_block_playing() {
        if !plugins_available() {
            return;
        }
        let runtime = runtime();

        let pipeline = gst::Pipeline::new();
        let live = add_tams_output(&pipeline, "tams_live");
        let idle = add_tams_output(&pipeline, "tams_idle");
        feed_audio(&pipeline, &live.input("audio_input_0"), -1);
        feed_nothing(&pipeline, &idle.input("audio_input_0"));
        live.run_setups(&runtime);
        idle.run_setups(&runtime);

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let (result, current, pending) = pipeline.state(gst::ClockTime::from_seconds(15));
        // Long enough for the fed block to close its first 2 s segment.
        std::thread::sleep(Duration::from_secs(3));
        let live_segments = live.segments();
        let idle_segments = idle.segments();
        let error = bus_error(&pipeline);
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");
        runtime.shutdown_background();

        assert_eq!(
            (result.expect("pipeline state readable"), current, pending),
            (
                gst::StateChangeSuccess::Success,
                gst::State::Playing,
                gst::State::VoidPending
            ),
            "a TAMS Output with no data held the pipeline out of PLAYING"
        );
        assert_eq!(error, None, "the pipeline posted an error");
        assert!(
            total_bytes(&live_segments) > 0,
            "the TAMS Output with data wrote nothing: {:?}",
            live_segments
        );
        assert_eq!(
            total_bytes(&idle_segments),
            0,
            "the TAMS Output with no data wrote content: {:?}",
            idle_segments
        );
    }

    /// A TAMS Output that gets data must still write it, through to EOS.
    ///
    /// Counterpart to the test above: a sink kept out of the pipeline for good
    /// would satisfy that one and write nothing.
    #[test]
    fn tams_output_with_data_still_writes_segments() {
        if !plugins_available() {
            return;
        }
        let runtime = runtime();

        let pipeline = gst::Pipeline::new();
        let tams = add_tams_output(&pipeline, "tams_live");
        // About 2.3 s of audio: more than one 2 s segment.
        feed_audio(&pipeline, &tams.input("audio_input_0"), 100);
        tams.run_setups(&runtime);

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let reached_eos = wait_for_eos(&pipeline, Duration::from_secs(30));
        let segments = tams.segments();
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");
        runtime.shutdown_background();

        assert!(reached_eos, "pipeline never reached EOS within 30s");
        assert!(
            segments.len() >= 2,
            "expected the audio to span two segments, got {:?}",
            segments
        );
        assert!(
            total_bytes(&segments) > 0,
            "the segments are empty: {:?}",
            segments
        );
    }

    // #937: one MPEG-TS TAMS Output with a muxed track that never carries data.
    // The report was that the other tracks then write nothing while the flow shows
    // PLAYING with no error. These two tests run that case against the segmenter
    // as it is: a track with no caps must not hold the others.

    /// Wait up to `timeout` for segment bytes on disk or a bus error. Returns
    /// the bytes seen and the first error, if any.
    fn wait_for_bytes(
        pipeline: &gst::Pipeline,
        out: &TamsOutput,
        timeout: Duration,
    ) -> (u64, Option<String>) {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(error) = bus_error(pipeline) {
                return (total_bytes(&out.segments()), Some(error));
            }
            let bytes = total_bytes(&out.segments());
            if bytes > 0 || Instant::now() >= deadline {
                return (bytes, None);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn assert_playing(pipeline: &gst::Pipeline) {
        let (result, current, pending) = pipeline.state(gst::ClockTime::from_seconds(15));
        assert_eq!(
            (result.expect("pipeline state readable"), current, pending),
            (
                gst::StateChangeSuccess::Success,
                gst::State::Playing,
                gst::State::VoidPending
            ),
            "the pipeline did not reach PLAYING"
        );
    }

    /// Audio only: `audio_input_0` is live, `audio_input_1` never carries data.
    #[test]
    fn one_silent_audio_track_does_not_hold_the_other_audio_track() {
        if !plugins_available() {
            return;
        }
        let runtime = runtime();
        let pipeline = gst::Pipeline::new();
        let out = add_tams_output_props(
            &pipeline,
            "tams_two_audio",
            &[
                (
                    "gateway_url",
                    PropertyValue::String(UNREACHABLE_GATEWAY.into()),
                ),
                ("segment_duration_ms", PropertyValue::UInt(1000)),
                ("container", PropertyValue::String("mpegts".into())),
                ("num_video_tracks", PropertyValue::UInt(0)),
                ("num_audio_tracks", PropertyValue::UInt(2)),
            ],
        );
        feed_audio(&pipeline, &out.input("audio_input_0"), -1);
        feed_nothing(&pipeline, &out.input("audio_input_1"));
        out.run_setups(&runtime);

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let (bytes, error) = wait_for_bytes(&pipeline, &out, Duration::from_secs(20));
        assert_playing(&pipeline);
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");
        runtime.shutdown_background();

        assert_eq!(error, None, "the pipeline posted an error");
        assert!(
            bytes > 0,
            "a silent audio track held the live one: no segment bytes in 20 s ({:?})",
            out.segments()
        );
    }

    /// Video (x264 with B-frames) is the reference; the one audio track never
    /// carries data.
    #[test]
    fn silent_audio_track_does_not_hold_video() {
        if !plugins_available()
            || !common::plugins_available(&["videotestsrc", "x264enc", "capsfilter"])
        {
            return;
        }
        let runtime = runtime();
        let pipeline = gst::Pipeline::new();
        let out = add_tams_output_props(
            &pipeline,
            "tams_video_silent_audio",
            &[
                (
                    "gateway_url",
                    PropertyValue::String(UNREACHABLE_GATEWAY.into()),
                ),
                ("segment_duration_ms", PropertyValue::UInt(1000)),
                ("container", PropertyValue::String("mpegts".into())),
                ("num_video_tracks", PropertyValue::UInt(1)),
                ("num_audio_tracks", PropertyValue::UInt(1)),
            ],
        );
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 160)
                    .field("height", 90)
                    .field("framerate", gst::Fraction::new(50, 1))
                    .build(),
            )
            .build()
            .unwrap();
        let enc = x264_with_bframes();
        pipeline.add_many([&src, &caps, &enc]).unwrap();
        gst::Element::link_many([&src, &caps, &enc]).unwrap();
        enc.link(&out.input("video_input_0")).unwrap();
        feed_nothing(&pipeline, &out.input("audio_input_0"));
        out.run_setups(&runtime);

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let (bytes, error) = wait_for_bytes(&pipeline, &out, Duration::from_secs(20));
        assert_playing(&pipeline);
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");
        runtime.shutdown_background();

        assert_eq!(error, None, "the pipeline posted an error");
        assert!(
            bytes > 0,
            "a silent audio track held the video: no segment bytes in 20 s ({:?})",
            out.segments()
        );
    }

    // #937: the reference track (video here) carries no data. The block keeps
    // waiting and writes nothing; after a bounded wait it posts one warning
    // naming the input, and recording starts by itself when the video comes.

    /// Warnings naming `video_in_0` and errors seen on the bus so far.
    #[derive(Default)]
    struct BusSeen {
        reference_warnings: Vec<String>,
        errors: Vec<String>,
    }

    /// Move everything on the bus into `seen`.
    fn drain_bus(pipeline: &gst::Pipeline, seen: &mut BusSeen) {
        let bus = pipeline.bus().expect("pipeline has a bus");
        while let Some(msg) = bus.pop() {
            match msg.view() {
                gst::MessageView::Warning(w) => {
                    let text = w.error().to_string();
                    if text.contains("video_in_0") {
                        seen.reference_warnings.push(text);
                    }
                }
                gst::MessageView::Error(e) => seen.errors.push(format!(
                    "{:?}: {} ({:?})",
                    e.src().map(|s| s.path_string()),
                    e.error(),
                    e.debug()
                )),
                _ => {}
            }
        }
    }

    /// A TAMS Output with one video and one audio track (1 s segments), the
    /// audio live and the video input fed by a silent source, which is returned.
    fn video_and_audio_output(pipeline: &gst::Pipeline, name: &str) -> (TamsOutput, gst::Element) {
        let out = add_tams_output_props(
            pipeline,
            name,
            &[
                (
                    "gateway_url",
                    PropertyValue::String(UNREACHABLE_GATEWAY.into()),
                ),
                ("segment_duration_ms", PropertyValue::UInt(1000)),
                ("container", PropertyValue::String("mpegts".into())),
                ("num_video_tracks", PropertyValue::UInt(1)),
                ("num_audio_tracks", PropertyValue::UInt(1)),
            ],
        );
        feed_audio(pipeline, &out.input("audio_input_0"), -1);
        let silent = feed_nothing(pipeline, &out.input("video_input_0"));
        (out, silent)
    }

    /// Poll the bus until a warning naming the video input has arrived or
    /// `timeout` has passed.
    fn wait_for_reference_warning(pipeline: &gst::Pipeline, seen: &mut BusSeen, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            drain_bus(pipeline, seen);
            if !seen.reference_warnings.is_empty() || !seen.errors.is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Video never fed, audio live: one warning naming `video_in_0` within a
    /// bounded time, no error, still PLAYING, nothing written, and no second
    /// warning while the wait goes on.
    #[test]
    fn empty_video_reference_posts_one_warning_and_writes_nothing() {
        if !plugins_available() {
            return;
        }
        let runtime = runtime();
        let pipeline = gst::Pipeline::new();
        let (out, _silent) = video_and_audio_output(&pipeline, "tams_empty_video");
        out.run_setups(&runtime);

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let mut seen = BusSeen::default();
        wait_for_reference_warning(&pipeline, &mut seen, Duration::from_secs(30));
        // The warning is a one-off: give a repeat time to show.
        std::thread::sleep(Duration::from_secs(4));
        drain_bus(&pipeline, &mut seen);
        assert_playing(&pipeline);
        let bytes = total_bytes(&out.segments());
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");
        runtime.shutdown_background();

        assert_eq!(
            seen.errors,
            Vec::<String>::new(),
            "the pipeline posted an error"
        );
        assert_eq!(
            seen.reference_warnings.len(),
            1,
            "expected exactly one warning naming video_in_0: {:?}",
            seen.reference_warnings
        );
        assert_eq!(bytes, 0, "something was written without a reference");
    }

    /// The video starts after the warning: segment bytes get written without
    /// a restart, and the warning stays the only one.
    #[test]
    fn video_reference_starting_late_starts_recording_by_itself() {
        if !plugins_available()
            || !common::plugins_available(&["videotestsrc", "x264enc", "capsfilter"])
        {
            return;
        }
        let runtime = runtime();
        let pipeline = gst::Pipeline::new();
        let (out, silent) = video_and_audio_output(&pipeline, "tams_late_video");
        out.run_setups(&runtime);

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let mut seen = BusSeen::default();
        wait_for_reference_warning(&pipeline, &mut seen, Duration::from_secs(30));
        let warned = !seen.reference_warnings.is_empty();
        let bytes_before = total_bytes(&out.segments());

        // The camera connects: a live encoded source joins the running flow.
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 160)
                    .field("height", 90)
                    .field("framerate", gst::Fraction::new(50, 1))
                    .build(),
            )
            .build()
            .unwrap();
        let enc = x264_with_bframes();
        // The silent source leaves the input the camera takes over.
        silent.unlink(&out.input("video_input_0"));
        silent.set_state(gst::State::Null).unwrap();
        pipeline.remove(&silent).unwrap();
        let chain = [&src, &caps, &enc];
        pipeline.add_many(chain).unwrap();
        gst::Element::link_many(chain).unwrap();
        enc.link(&out.input("video_input_0")).unwrap();
        for element in chain {
            element.sync_state_with_parent().unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut bytes = 0;
        while Instant::now() < deadline && seen.errors.is_empty() {
            drain_bus(&pipeline, &mut seen);
            bytes = total_bytes(&out.segments());
            if bytes > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        drain_bus(&pipeline, &mut seen);
        assert_playing(&pipeline);
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");
        runtime.shutdown_background();

        assert!(warned, "no warning naming video_in_0 within 30 s");
        assert_eq!(bytes_before, 0, "something was written without a reference");
        assert_eq!(
            seen.errors,
            Vec::<String>::new(),
            "the pipeline posted an error"
        );
        assert!(
            bytes > 0,
            "recording did not start when the video came ({:?})",
            out.segments()
        );
        assert_eq!(
            seen.reference_warnings.len(),
            1,
            "expected exactly one warning naming video_in_0: {:?}",
            seen.reference_warnings
        );
    }
}

/// A stub TAMS gateway: accepts flows, hands out upload URLs on itself, and
/// records each registered segment's `(tams flow id, timerange)`.
mod stub_gateway {
    use axum::extract::{Path, Query, State};
    use axum::routing::{post, put};
    use axum::{Json, Router};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    pub type Registered = Arc<Mutex<Vec<(String, String)>>>;
    /// Each registered segment's timerange and the bytes uploaded for it.
    pub type Segments = Arc<Mutex<Vec<(String, axum::body::Bytes)>>>;
    /// Each flow registration (`PUT /flows/{id}`) body, in order.
    pub type Flows = Arc<Mutex<Vec<serde_json::Value>>>;
    /// Each segment deletion (`DELETE /flows/{id}/segments`): `(tams flow id,
    /// timerange)`, in order.
    pub type Deleted = Arc<Mutex<Vec<(String, String)>>>;
    /// Each segment registration's `(timerange, ts_offset)`, in order; `None`
    /// when the registration carried no `ts_offset`.
    pub type TsOffsets = Arc<Mutex<Vec<(String, Option<String>)>>>;

    #[derive(Clone)]
    struct Stub {
        base: String,
        registered: Registered,
        uploads: Arc<Mutex<HashMap<String, axum::body::Bytes>>>,
        segments: Segments,
        flows: Flows,
        deleted: Deleted,
        ts_offsets: TsOffsets,
    }

    /// Start the stub on a free local port; returns its base URL.
    pub fn start(runtime: &tokio::runtime::Runtime) -> (String, Registered) {
        let (base, registered, _) = start_keeping_bytes(runtime);
        (base, registered)
    }

    /// As [`start`], also keeping each registered segment's bytes.
    pub fn start_keeping_bytes(
        runtime: &tokio::runtime::Runtime,
    ) -> (String, Registered, Segments) {
        let (base, registered, segments, _) = start_recording(runtime);
        (base, registered, segments)
    }

    /// As [`start_keeping_bytes`], also recording each registration's
    /// `ts_offset`.
    pub fn start_with_ts_offsets(
        runtime: &tokio::runtime::Runtime,
    ) -> (String, Segments, TsOffsets) {
        let (base, _, segments, _, _, ts_offsets) = start_all(runtime);
        (base, segments, ts_offsets)
    }

    /// As [`start_keeping_bytes`], also recording each flow registration.
    pub fn start_recording(
        runtime: &tokio::runtime::Runtime,
    ) -> (String, Registered, Segments, Flows) {
        let (base, registered, segments, flows, _, _) = start_all(runtime);
        (base, registered, segments, flows)
    }

    /// As [`start`], also recording each segment deletion.
    pub fn start_with_deletions(
        runtime: &tokio::runtime::Runtime,
    ) -> (String, Registered, Deleted) {
        let (base, registered, _, _, deleted, _) = start_all(runtime);
        (base, registered, deleted)
    }

    fn start_all(
        runtime: &tokio::runtime::Runtime,
    ) -> (String, Registered, Segments, Flows, Deleted, TsOffsets) {
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .expect("bind stub gateway");
        let base = format!("http://{}", listener.local_addr().unwrap());
        let registered: Registered = Arc::default();
        let segments: Segments = Arc::default();
        let flows: Flows = Arc::default();
        let deleted: Deleted = Arc::default();
        let ts_offsets: TsOffsets = Arc::default();
        let stub = Stub {
            base: base.clone(),
            registered: registered.clone(),
            uploads: Arc::default(),
            segments: segments.clone(),
            flows: flows.clone(),
            deleted: deleted.clone(),
            ts_offsets: ts_offsets.clone(),
        };
        let app =
            Router::new()
                .route(
                    "/flows/{id}",
                    put(
                        |State(s): State<Stub>, Json(body): Json<serde_json::Value>| async move {
                            s.flows.lock().unwrap().push(body);
                            axum::http::StatusCode::CREATED
                        },
                    ),
                )
                .route(
                    "/flows/{id}/storage",
                    post(|State(s): State<Stub>, Path(id): Path<String>| async move {
                        let object_id = format!("{}-{}", id, uuid::Uuid::new_v4());
                        Json(serde_json::json!({ "media_objects": [{
                            "object_id": object_id,
                            "put_url": {
                                "url": format!("{}/upload/{}", s.base, object_id),
                                "content-type": "video/mp2t"
                            }
                        }]}))
                    }),
                )
                // Read the whole body before answering. Answering first resets the
                // connection under a large upload, and the uploader's retry backoff
                // (1 s and up) then held segments back past the end of the test.
                .route(
                    "/upload/{obj}",
                    put(
                        |State(s): State<Stub>,
                         Path(obj): Path<String>,
                         body: axum::body::Bytes| async move {
                            s.uploads.lock().unwrap().insert(obj, body);
                            axum::http::StatusCode::OK
                        },
                    ),
                )
                .route(
                    "/flows/{id}/segments",
                    post(
                        |State(s): State<Stub>,
                         Path(id): Path<String>,
                         Json(body): Json<serde_json::Value>| async move {
                            let tr = body["timerange"].as_str().unwrap_or_default().to_string();
                            let obj = body["object_id"].as_str().unwrap_or_default();
                            if let Some(bytes) = s.uploads.lock().unwrap().remove(obj) {
                                s.segments.lock().unwrap().push((tr.clone(), bytes));
                            }
                            let off = body["ts_offset"].as_str().map(String::from);
                            s.ts_offsets.lock().unwrap().push((tr.clone(), off));
                            s.registered.lock().unwrap().push((id, tr));
                            axum::http::StatusCode::CREATED
                        },
                    )
                    .delete(
                        |State(s): State<Stub>,
                         Path(id): Path<String>,
                         Query(q): Query<HashMap<String, String>>| async move {
                            let tr = q.get("timerange").cloned().unwrap_or_default();
                            s.deleted.lock().unwrap().push((id, tr));
                            axum::http::StatusCode::ACCEPTED
                        },
                    ),
                )
                .with_state(stub);
        runtime.spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base, registered, segments, flows, deleted, ts_offsets)
    }
}

/// Start of a TAMS timerange `[s:ns_s:ns)` in nanoseconds.
fn timerange_start_ns(tr: &str) -> u64 {
    let start = tr
        .trim_start_matches(['[', '('])
        .split('_')
        .next()
        .unwrap_or("");
    let (s, ns) = start.split_once(':').unwrap_or((start, "0"));
    s.parse::<u64>().unwrap() * 1_000_000_000 + ns.parse::<u64>().unwrap()
}

/// End of a TAMS timerange `[s:ns_s:ns)` in nanoseconds.
fn timerange_end_ns(tr: &str) -> u64 {
    let end = tr
        .trim_end_matches([']', ')'])
        .rsplit('_')
        .next()
        .unwrap_or("");
    let (s, ns) = end.split_once(':').unwrap_or((end, "0"));
    s.parse::<u64>().unwrap() * 1_000_000_000 + ns.parse::<u64>().unwrap()
}

/// Several TAMS Outputs in one pipeline must agree on where a buffer sits on the
/// TAI timeline. Each block used to sample TAI on its own when its first segment
/// opened, so a block whose data arrived later put the same buffers later on the
/// timeline (#966).
mod shared_timeline {
    use super::*;

    /// The TAMS flow id an MPEG-TS TAMS Output without a `tams_key` writes to.
    fn flow_of(t: &TamsOutput) -> String {
        uuid::Uuid::new_v5(
            &uuid::Uuid::from_u128(0x7a3f_2b10_5c84_4e6d_9f12_a8b7_c6d5_e4f3),
            format!("{}:mux", t.instance_id).as_bytes(),
        )
        .to_string()
    }

    /// The same encoded audio goes to two TAMS Outputs, one of them through a
    /// queue that holds it back 600 ms. Both must register the same timeranges,
    /// split on the TAI grid.
    #[test]
    fn late_arrival_does_not_shift_the_timeline() {
        if !plugins_available() || !common::plugins_available(&["tee", "queue"]) {
            return;
        }
        let runtime = runtime();
        let (gateway, registered) = stub_gateway::start(&runtime);

        let pipeline = gst::Pipeline::new();
        let prompt = add_tams_output_to(&pipeline, "tams_prompt", &gateway, 1);
        let late = add_tams_output_to(&pipeline, "tams_late", &gateway, 1);

        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let conv = gst::ElementFactory::make("audioconvert").build().unwrap();
        let resample = gst::ElementFactory::make("audioresample").build().unwrap();
        let enc = gst::ElementFactory::make("avenc_aac").build().unwrap();
        let tee = gst::ElementFactory::make("tee").build().unwrap();
        let q_prompt = gst::ElementFactory::make("queue").build().unwrap();
        // Holds buffers back without changing their timestamps: late arrival.
        let q_late = gst::ElementFactory::make("queue")
            .property("min-threshold-time", 600_000_000u64)
            .property("max-size-time", 0u64)
            .property("max-size-buffers", 0u32)
            .property("max-size-bytes", 0u32)
            .build()
            .unwrap();
        pipeline
            .add_many([&src, &conv, &resample, &enc, &tee, &q_prompt, &q_late])
            .unwrap();
        gst::Element::link_many([&src, &conv, &resample, &enc, &tee]).unwrap();
        gst::Element::link_many([&tee, &q_prompt, &prompt.input("audio_input_0")]).unwrap();
        gst::Element::link_many([&tee, &q_late, &late.input("audio_input_0")]).unwrap();

        let flow_id = uuid::Uuid::new_v4();
        prompt.run_setups_in_flow(&runtime, flow_id);
        late.run_setups_in_flow(&runtime, flow_id);

        pipeline.set_state(gst::State::Playing).unwrap();
        // Several 1 s segments per block, then let the uploads land.
        std::thread::sleep(Duration::from_millis(4_500));
        let error = bus_error(&pipeline);
        pipeline.set_state(gst::State::Null).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let registered = registered.lock().unwrap().clone();
        runtime.shutdown_background();
        assert_eq!(error, None, "the pipeline posted an error");

        let ranges = |flow: String| -> Vec<String> {
            registered
                .iter()
                .filter(|(f, _)| *f == flow)
                .map(|(_, tr)| tr.clone())
                .collect()
        };
        let a = ranges(flow_of(&prompt));
        let b = ranges(flow_of(&late));
        assert!(
            a.len() >= 2 && b.len() >= 2,
            "too few segments registered: {:?} / {:?}",
            a,
            b
        );
        // Same input buffers, same split points: the timeranges must be equal,
        // not shifted by the 600 ms the late block waited for its data.
        let n = a.len().min(b.len());
        assert_eq!(
            a[..n],
            b[..n],
            "first segment starts differ by {} ms",
            timerange_start_ns(&b[0]) as i128 / 1_000_000
                - timerange_start_ns(&a[0]) as i128 / 1_000_000
        );
        // After the first, segments start on the 1 s TAI grid: at the first AAC
        // frame (1024 samples, ~21 ms) at or after a whole second.
        for tr in &a[1..] {
            let into_second = timerange_start_ns(tr) % 1_000_000_000;
            assert!(
                into_second < 25_000_000,
                "segment {} starts {} ms past the 1 s TAI grid",
                tr,
                into_second / 1_000_000
            );
        }
    }

    /// With an encoder in front, segments after the first two start on the TAI
    /// grid, also when the GOP is shorter than a segment and its keyframes are
    /// off the grid: TAMS Output asks for a keyframe one grid point ahead.
    /// splitmuxsink's own request comes only when the fragment before the split
    /// opens, after the encoder has passed the split point, so it forced a
    /// keyframe at once, off the grid, and every split followed it.
    ///
    /// The encoder is the Video Encoder block with
    /// `min_keyframe_request_interval_ms` 0.
    #[test]
    fn encoder_keyframes_follow_the_grid() {
        keyframes_follow_the_grid(Some(0));
    }

    /// The same with the Video Encoder block's default 1 s keyframe-request
    /// floor (kept for WebRTC PLI storms). The base-class floor it used to set
    /// dropped grid requests that came sooner than a second after the last
    /// forced keyframe, so boundaries left the grid with nothing in the log.
    /// The block now limits only immediate requests.
    #[test]
    fn encoder_keyframes_follow_the_grid_with_default_floor() {
        keyframes_follow_the_grid(None);
    }

    /// 500 ms segments (`segment_duration_ms`): boundaries on the 500 ms TAI
    /// grid, with a GOP of one segment, from the fourth segment on: the
    /// keyframe for the third is asked for when the first opens, only 0.5 to
    /// 1 s ahead, less than x264's latency in about a third of the runs.
    #[test]
    fn encoder_keyframes_follow_a_subsecond_grid() {
        keyframes_follow_a_grid(None, ("segment_duration_ms", 500), 500_000_000);
    }

    fn keyframes_follow_the_grid(min_keyframe_request_interval_ms: Option<u64>) {
        keyframes_follow_a_grid(
            min_keyframe_request_interval_ms,
            ("segment_duration_ms", 1000),
            1_000_000_000,
        );
    }

    fn keyframes_follow_a_grid(
        min_keyframe_request_interval_ms: Option<u64>,
        segment: (&str, u64),
        segment_ns: u64,
    ) {
        if !plugins_available()
            || !common::plugins_available(&[
                "videotestsrc",
                "x264enc",
                "h264parse",
                "videoconvert",
                "capsfilter",
            ])
        {
            return;
        }
        let runtime = runtime();
        let (gateway, registered) = stub_gateway::start(&runtime);

        let pipeline = gst::Pipeline::new();
        let out = add_tams_output_segment(&pipeline, "tams_video", &gateway, segment, true);
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 320)
                    .field("height", 180)
                    .field("framerate", gst::Fraction::new(50, 1))
                    .build(),
            )
            .build()
            .unwrap();
        // The Video Encoder block as an ingest flow sets it up: a 0.5 s GOP.
        // Its natural keyframes fall wherever the stream started, not on the
        // grid.
        let mut enc_props: HashMap<String, PropertyValue> = [
            ("codec", PropertyValue::String("h264".into())),
            (
                "encoder_preference",
                PropertyValue::String("software".into()),
            ),
            ("quality_preset", PropertyValue::String("fast".into())),
            ("tune", PropertyValue::String("fastdecode".into())),
            ("keyframe_interval", PropertyValue::UInt(25)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        if let Some(ms) = min_keyframe_request_interval_ms {
            enc_props.insert(
                "min_keyframe_request_interval_ms".to_string(),
                PropertyValue::UInt(ms),
            );
        }
        let enc_id = format!("videoenc_{}", uuid::Uuid::new_v4().simple());
        let enc_built = VideoEncBuilder
            .build(&enc_id, &enc_props, &common::block::context())
            .expect("Video Encoder block builds");
        let enc_elements = common::block::install(&pipeline, &enc_built);
        // B-frames, which the block does not set: see the repo rule on tests
        // that read video timestamps.
        enc_elements[&format!("{}:encoder", enc_id)].set_property("bframes", 2u32);
        let enc_in = &enc_elements[&format!("{}:input", enc_id)];
        let enc_out = &enc_elements[&format!("{}:capsfilter", enc_id)];
        pipeline.add_many([&src, &caps]).unwrap();
        gst::Element::link_many([&src, &caps, enc_in]).unwrap();
        enc_out.link(&out.input("video_input_0")).unwrap();

        out.run_setups_in_flow(&runtime, uuid::Uuid::new_v4());
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(6_500));
        let error = bus_error(&pipeline);
        pipeline.set_state(gst::State::Null).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let registered = registered.lock().unwrap().clone();
        runtime.shutdown_background();
        assert_eq!(error, None, "the pipeline posted an error");

        // This test's TAMS flow only: the stub records whatever reaches its
        // port (#1711).
        let own_flow = flow_of(&out);
        let ranges: Vec<String> = registered
            .iter()
            .filter(|(f, _)| *f == own_flow)
            .map(|(_, tr)| tr.clone())
            .collect();
        assert!(
            !ranges.is_empty(),
            "no segment registered for this test's TAMS flow {}; the stub recorded: {:?}",
            own_flow,
            registered
        );
        assert!(
            ranges.len() >= 4,
            "too few segments registered: {:?}",
            ranges
        );
        // The first split is requested too late to be forced, and those
        // requested at the same moment less than the encoder's latency ahead
        // may be forced off the grid (with 500 ms segments the second split).
        // From the first fragment requested far enough ahead on, each starts
        // within a frame (20 ms) of a TAI grid point (a multiple of the
        // segment length).
        let first_on_grid = strom::tams::tai_mapping::first_on_grid_fragment(segment_ns) as usize;
        assert!(
            ranges.len() > first_on_grid + 1,
            "too few segments registered: {:?}",
            ranges
        );
        for tr in &ranges[first_on_grid..] {
            let into_segment = timerange_start_ns(tr) % segment_ns;
            assert!(
                into_segment < 20_000_000,
                "segment {} starts {} ms past the {} ms TAI grid (all: {:?})",
                tr,
                into_segment / 1_000_000,
                segment_ns / 1_000_000,
                ranges
            );
        }
    }
}

/// The last segment of a run, which no next segment closes, must register the
/// duration it holds, not a full segment length.
mod last_segment {
    use super::*;

    #[test]
    fn last_segment_before_eos_ends_at_its_last_frame() {
        if !plugins_available()
            || !common::plugins_available(&["videotestsrc", "x264enc", "capsfilter"])
        {
            return;
        }
        const FRAME_NS: u64 = 20_000_000;
        const FRAMES: u64 = 80; // 1.6 s at 50 fps
        let runtime = runtime();
        let (gateway, registered) = stub_gateway::start(&runtime);

        let pipeline = gst::Pipeline::new();
        let mut out = add_tams_output_with(&pipeline, "tams_tail", &gateway, 1, true);
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .property("num-buffers", FRAMES as i32)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 160)
                    .field("height", 90)
                    .field("framerate", gst::Fraction::new(50, 1))
                    .build(),
            )
            .build()
            .unwrap();
        let enc = x264_with_bframes();
        pipeline.add_many([&src, &caps, &enc]).unwrap();
        gst::Element::link_many([&src, &caps, &enc]).unwrap();
        enc.link(&out.input("video_input_0")).unwrap();

        out.run_setups_in_flow(&runtime, uuid::Uuid::new_v4());
        pipeline.set_state(gst::State::Playing).unwrap();
        let reached_eos = wait_for_eos(&pipeline, Duration::from_secs(30));
        pipeline.set_state(gst::State::Null).unwrap();
        // Finalize the pipeline as stopping a flow does: the uploader's channel
        // closes and it flushes the last segment.
        out.release_elements();
        drop(enc);
        drop(caps);
        drop(src);
        drop(pipeline);
        let deadline = Instant::now() + Duration::from_secs(10);
        while registered.lock().unwrap().len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(500));
        let mut ranges: Vec<String> = registered
            .lock()
            .unwrap()
            .iter()
            .map(|(_, tr)| tr.clone())
            .collect();
        runtime.shutdown_background();
        assert!(reached_eos, "pipeline never reached EOS");
        ranges.sort_by_key(|tr| timerange_start_ns(tr));
        assert!(ranges.len() >= 2, "too few segments: {:?}", ranges);
        // The segments cover the frames exactly: from the first frame to the
        // end of the last one, with the last segment no longer than 1 s. Cuts
        // follow the wall clock, so it is exactly 1 s when the next cut falls
        // where the input ends.
        let first = timerange_start_ns(&ranges[0]);
        let last = ranges.last().unwrap();
        assert_eq!(
            timerange_end_ns(last) - first,
            FRAMES * FRAME_NS,
            "segments: {:?}",
            ranges
        );
        assert!(
            timerange_end_ns(last) - timerange_start_ns(last) <= 1_000_000_000,
            "last segment claims more than a second: {}",
            last
        );
    }

    /// Frames a decoder gets out of an MPEG-TS segment.
    pub(super) fn decoded_frames(ts: &[u8]) -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("segment.ts");
        std::fs::write(&path, ts).unwrap();
        let pipeline = file_pipeline(
            &path,
            "tsdemux ! h264parse ! avdec_h264 ! fakesink name=out",
        );
        let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = frames.clone();
        let sink = pipeline.by_name("out").unwrap();
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        play_or_panic(&pipeline);
        let ended = wait_for_eos(&pipeline, Duration::from_secs(10));
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(ended, "decoding a segment never reached EOS");
        frames.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// One run of live video into a TAMS Output, stopped as stopping a flow
    /// does (stop drains, then NULL, no EOS from upstream) `run_ms` in.
    /// Returns the last segment's timerange and decoded frame count.
    fn last_segment_after_stop(run_ms: u64) -> (String, u64) {
        let mut segs = run_and_stop(run_ms, None);
        let (tr, bytes) = segs.pop().unwrap();
        (tr, decoded_frames(&bytes))
    }

    /// One run of live video into a TAMS Output, stopped as stopping a flow
    /// does `run_ms` in. The frames whose running time is in `stall` (ms,
    /// `[from, to)`) never reach the encoder, as when the input stalls.
    /// Returns every registered segment's timerange and bytes, in order.
    fn run_and_stop(run_ms: u64, stall: Option<(u64, u64)>) -> Vec<(String, axum::body::Bytes)> {
        let runtime = runtime();
        let (gateway, registered, segments) = stub_gateway::start_keeping_bytes(&runtime);

        let pipeline = gst::Pipeline::new();
        let mut out = add_tams_output_with(&pipeline, "tams_stop", &gateway, 1, true);
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 160)
                    .field("height", 90)
                    .field("framerate", gst::Fraction::new(50, 1))
                    .build(),
            )
            .build()
            .unwrap();
        let enc = x264_with_bframes();
        pipeline.add_many([&src, &caps, &enc]).unwrap();
        gst::Element::link_many([&src, &caps, &enc]).unwrap();
        enc.link(&out.input("video_input_0")).unwrap();
        if let Some((from, to)) = stall {
            let (from, to) = (from * 1_000_000, to * 1_000_000);
            caps.static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    let pts = info.buffer().and_then(|b| b.pts()).map(|p| p.nseconds());
                    match pts {
                        Some(p) if p >= from && p < to => gst::PadProbeReturn::Drop,
                        _ => gst::PadProbeReturn::Ok,
                    }
                });
        }

        out.run_setups_in_flow(&runtime, uuid::Uuid::new_v4());
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(run_ms));
        // As `PipelineManager::stop`: the stop drains, then NULL.
        for drain in out.ctx.take_stop_drains() {
            drain();
        }
        pipeline.set_state(gst::State::Null).unwrap();
        out.release_elements();
        drop(enc);
        drop(caps);
        drop(src);
        drop(pipeline);

        let mut last_len = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(300));
            let len = registered.lock().unwrap().len();
            if len >= 2 && len == last_len {
                break;
            }
            last_len = len;
        }
        let mut segs = segments.lock().unwrap().clone();
        runtime.shutdown_background();
        segs.sort_by_key(|(tr, _)| timerange_start_ns(tr));
        assert!(segs.len() >= 2, "too few segments: {}", segs.len());
        segs
    }

    /// The input stalls for 2.3 s inside a segment (frames dropped before
    /// the encoder, as by a leaky queue under load). The segment before the
    /// stall must end where its media ends, not claim the stall
    /// (seen live: a 6.248 s timerange over 0.9 s of video).
    #[test]
    fn a_stalled_input_leaves_a_hole_not_a_long_segment() {
        if !plugins_available()
            || !common::plugins_available(&[
                "videotestsrc",
                "x264enc",
                "capsfilter",
                "tsdemux",
                "h264parse",
                "avdec_h264",
            ])
        {
            return;
        }
        const FRAME_NS: u64 = 20_000_000;
        let segs = run_and_stop(4_500, Some((1_300, 3_600)));
        let ranges: Vec<(u64, u64)> = segs
            .iter()
            .map(|(tr, _)| (timerange_start_ns(tr), timerange_end_ns(tr)))
            .collect();
        let all: Vec<&String> = segs.iter().map(|(tr, _)| tr).collect();
        for (s, e) in &ranges {
            assert!(
                e - s <= 1_000_000_000 + FRAME_NS,
                "a segment claims more than its length: {:?}",
                all
            );
        }
        // The stall is a hole between two segments.
        let hole = ranges
            .windows(2)
            .map(|w| w[1].0.saturating_sub(w[0].1))
            .max()
            .unwrap_or(0);
        assert!(hole >= 2_000_000_000, "no hole for the stall: {:?}", all);
        // Every segment holds what its timerange claims.
        for ((tr, bytes), (s, e)) in segs.iter().zip(&ranges) {
            assert_eq!(
                decoded_frames(bytes) * FRAME_NS,
                e - s,
                "segment {} of {:?}",
                tr,
                all
            );
        }
    }

    /// A stopped flow sends no EOS. The muxer still holds the tail of the
    /// last frame it took in (mpegtsmux packs 7 TS packets per buffer), so
    /// without draining it the last segment claims a frame it does not hold.
    #[test]
    fn last_segment_after_stop_holds_what_its_timerange_claims() {
        if !plugins_available()
            || !common::plugins_available(&[
                "videotestsrc",
                "x264enc",
                "capsfilter",
                "tsdemux",
                "h264parse",
                "avdec_h264",
            ])
        {
            return;
        }
        const FRAME_NS: u64 = 20_000_000;
        let mut results = Vec::new();
        for run_ms in [1_330, 1_570, 1_810, 2_250] {
            let (tr, frames) = last_segment_after_stop(run_ms);
            let claimed = timerange_end_ns(&tr) - timerange_start_ns(&tr);
            results.push((tr, frames, claimed));
        }
        for (tr, frames, claimed) in &results {
            assert_eq!(
                frames * FRAME_NS,
                *claimed,
                "last segment {} holds {} frames; all runs: {:?}",
                tr,
                frames,
                results
            );
        }
    }
}

/// A segment is closed, uploaded and registered as soon as the first frame
/// after it has arrived, not a GOP later. `splitmuxsink` decided on a split
/// only once the GOP after it was complete, so each segment waited one more
/// GOP (500 ms here) before it was even closed.
mod close_at_boundary {
    use super::*;
    use std::sync::Arc;
    use std::time::SystemTime;

    /// TAI minus UTC, as TAMS Output maps the host clock when nothing better
    /// is known (`strom_types::tai::TAI_MINUS_UTC_NS`).
    const TAI_MINUS_UTC_NS: u64 = 37_000_000_000;

    fn now_tai_ns() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
            + TAI_MINUS_UTC_NS
    }

    fn end_ns(tr: &str) -> u64 {
        let end = tr
            .trim_end_matches([']', ')'])
            .rsplit('_')
            .next()
            .unwrap_or("");
        let (s, ns) = end.split_once(':').unwrap_or((end, "0"));
        s.parse::<u64>().unwrap() * 1_000_000_000 + ns.parse::<u64>().unwrap()
    }

    /// Live 50 fps video (x264 with B-frames, GOP 25) into a TAMS Output with
    /// 500 ms segments, also fed live AAC when `audio` is set. Returns each
    /// registered segment with how long after its end it was registered,
    /// and its bytes, in order.
    fn run(audio: bool, run_ms: u64) -> Vec<(String, u64, axum::body::Bytes)> {
        run_in(audio, run_ms, "mpegts")
    }

    /// As [`run`], in `container` (`mpegts` or `mp4`).
    fn run_in(audio: bool, run_ms: u64, container: &str) -> Vec<(String, u64, axum::body::Bytes)> {
        let runtime = runtime();
        let (gateway, registered, segments) = stub_gateway::start_keeping_bytes(&runtime);

        let pipeline = gst::Pipeline::new();
        let instance_id = format!("tams_close_{}", uuid::Uuid::new_v4().simple());
        let properties: HashMap<String, PropertyValue> = [
            ("gateway_url", PropertyValue::String(gateway.clone())),
            ("segment_duration_ms", PropertyValue::UInt(500)),
            ("container", PropertyValue::String(container.into())),
            ("num_video_tracks", PropertyValue::UInt(1)),
            ("num_audio_tracks", PropertyValue::UInt(audio as u64)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let ctx = BlockBuildContext::new(vec![], "all".to_string());
        let built = TamsOutputBuilder
            .build(&instance_id, &properties, &ctx)
            .expect("TAMS Output block builds");
        let mut out = TamsOutput {
            instance_id,
            gateway_url: gateway.clone(),
            ctx,
            elements: HashMap::new(),
        };
        for (id, element) in &built.elements {
            pipeline.add(element).unwrap();
            out.elements.insert(id.clone(), element.clone());
        }

        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 160)
                    .field("height", 90)
                    .field("framerate", gst::Fraction::new(50, 1))
                    .build(),
            )
            .build()
            .unwrap();
        let enc = x264_with_bframes();
        pipeline.add_many([&src, &caps, &enc]).unwrap();
        gst::Element::link_many([&src, &caps, &enc]).unwrap();
        enc.link(&out.input("video_input_0")).unwrap();
        if audio {
            feed_audio(&pipeline, &out.input("audio_input_0"), -1);
        }

        let video_arrival = Arc::new(std::sync::atomic::AtomicU64::new(NONE));
        let audio_arrival = Arc::new(std::sync::atomic::AtomicU64::new(NONE));
        let audio_pts = Arc::new(std::sync::atomic::AtomicU64::new(NONE));
        probe_first_buffer(&out.input("video_input_0"), &video_arrival, None);
        if audio {
            probe_first_buffer(
                &out.input("audio_input_0"),
                &audio_arrival,
                Some(&audio_pts),
            );
        }

        out.run_setups_in_flow(&runtime, uuid::Uuid::new_v4());
        pipeline.set_state(gst::State::Playing).unwrap();
        // Note when each segment shows up at the gateway.
        let mut seen: Vec<(String, u64)> = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(run_ms);
        while Instant::now() < deadline {
            let now = now_tai_ns();
            for (_, tr) in registered.lock().unwrap().iter().skip(seen.len()) {
                seen.push((tr.clone(), now.saturating_sub(end_ns(tr))));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let error = bus_error(&pipeline);
        for drain in out.ctx.take_stop_drains() {
            drain();
        }
        pipeline.set_state(gst::State::Null).unwrap();
        out.release_elements();
        drop(pipeline);
        std::thread::sleep(Duration::from_millis(500));
        let bytes = segments.lock().unwrap().clone();
        runtime.shutdown_background();
        let load =
            |a: &Arc<std::sync::atomic::AtomicU64>| a.load(std::sync::atomic::Ordering::SeqCst);
        FIRST_BUFFERS.with(|f| {
            f.set(FirstBuffers {
                video_arrival_tai: load(&video_arrival),
                audio_arrival_tai: load(&audio_arrival),
                audio_pts: load(&audio_pts),
            })
        });
        assert_eq!(error, None, "the pipeline posted an error");
        seen.into_iter()
            .map(|(tr, age)| {
                let b = bytes
                    .iter()
                    .find(|(t, _)| *t == tr)
                    .map(|(_, b)| b.clone())
                    .unwrap_or_default();
                (tr, age, b)
            })
            .collect()
    }

    /// Whether an MPEG-TS segment carries video and audio packets, and the
    /// video frames a decoder gets out of it. `mpegtsmux` numbers its
    /// elementary streams from PID 0x41 in pad order: video, then audio.
    fn tracks_and_frames(ts: &[u8]) -> (bool, bool, u64) {
        let (video, audio) = ts_packet_counts(ts);
        (video > 0, audio > 0, last_segment::decoded_frames(ts))
    }

    /// The MPEG-TS packets of the video (PID 0x41) and audio (PID 0x42)
    /// streams in a segment.
    fn ts_packet_counts(ts: &[u8]) -> (usize, usize) {
        let pid_packets = |pid: u16| {
            ts.chunks(188)
                .filter(|p| p.len() == 188 && (((p[1] as u16 & 0x1f) << 8) | p[2] as u16) == pid)
                .count()
        };
        (pid_packets(0x41), pid_packets(0x42))
    }

    /// "No buffer seen" in [`FirstBuffers`].
    const NONE: u64 = u64::MAX;

    /// When the first video and audio buffers reached TAMS Output in the last
    /// [`run_in`] on this thread: the host clock as TAI ns at arrival, and the
    /// audio buffer's PTS. [`NONE`] where no buffer came. Diagnostics for
    /// #1554, to tell a late audio start from audio that arrived but was not
    /// written to the segment.
    #[derive(Clone, Copy)]
    struct FirstBuffers {
        video_arrival_tai: u64,
        audio_arrival_tai: u64,
        audio_pts: u64,
    }

    thread_local! {
        static FIRST_BUFFERS: std::cell::Cell<FirstBuffers> = const {
            std::cell::Cell::new(FirstBuffers {
                video_arrival_tai: NONE,
                audio_arrival_tai: NONE,
                audio_pts: NONE,
            })
        };
    }

    /// Record the arrival time (and PTS, if `pts` is given) of the first buffer
    /// on `target`'s sink pad. A buffer probe is used because the block exposes
    /// no other point to see data arrive; it only stores numbers in atomics, so
    /// it holds no GStreamer object.
    fn probe_first_buffer(
        target: &gst::Element,
        arrival_tai: &Arc<std::sync::atomic::AtomicU64>,
        pts: Option<&Arc<std::sync::atomic::AtomicU64>>,
    ) {
        use std::sync::atomic::Ordering::SeqCst;
        let arrival = arrival_tai.clone();
        let pts = pts.cloned();
        let pad = target.static_pad("sink").expect("TAMS Output input sink");
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if arrival
                .compare_exchange(NONE, now_tai_ns(), SeqCst, SeqCst)
                .is_ok()
            {
                if let (Some(pts), Some(gst::PadProbeData::Buffer(b))) = (&pts, &info.data) {
                    pts.store(b.pts().map_or(NONE, |t| t.nseconds()), SeqCst);
                }
            }
            gst::PadProbeReturn::Ok
        });
    }

    fn required() -> bool {
        plugins_available()
            && common::plugins_available(&[
                "videotestsrc",
                "x264enc",
                "capsfilter",
                "tsdemux",
                "h264parse",
                "avdec_h264",
                "fakesink",
            ])
    }

    #[test]
    fn a_segment_is_registered_as_soon_as_it_ends() {
        if !required() {
            return;
        }
        let segs = run(false, 4_000);
        // The first two are placed before keyframes follow the grid.
        let mut ages: Vec<u64> = segs.iter().skip(2).map(|(_, age, _)| *age).collect();
        assert!(ages.len() >= 3, "too few segments: {:?}", segs.len());
        ages.sort_unstable();
        let median = ages[ages.len() / 2];
        // The segment is closed by the first frame after it (20 ms), then
        // written and registered at a local stub. One more GOP is 500 ms.
        assert!(
            median < 250_000_000,
            "segments registered a median {} ms after their end (all: {:?})",
            median / 1_000_000,
            ages.iter().map(|a| a / 1_000_000).collect::<Vec<_>>()
        );
    }

    /// With audio muxed in, every segment holds both tracks, and the
    /// segments follow each other without holes or overlaps.
    #[test]
    fn audio_and_video_segments_follow_each_other() {
        if !required() || !common::plugins_available(&["avenc_aac"]) {
            return;
        }
        const FRAME_NS: u64 = 20_000_000;
        let segs = run(true, 3_500);
        assert!(segs.len() >= 4, "too few segments: {}", segs.len());
        for pair in segs.windows(2) {
            assert_eq!(
                end_ns(&pair[0].0),
                timerange_start_ns(&pair[1].0),
                "segments do not follow each other: {} then {}",
                pair[0].0,
                pair[1].0
            );
        }
        // Diagnostics for #1554, written on every run (stderr handle, not
        // `eprintln!`, so a passing test shows them too): when the first audio
        // buffer reached TAMS Output against where segment 1 starts. The
        // arrival times are the host clock as TAI; the segment ranges are media
        // time on the same grid, so the difference includes the pipeline's
        // latency. A negative lag means audio was there before segment 1 began.
        let first = FIRST_BUFFERS.with(|f| f.get());
        let seg1_start = segs.get(1).map(|(tr, _, _)| timerange_start_ns(tr));
        let lag_ms = match (seg1_start, first.audio_arrival_tai) {
            (Some(s), a) if a != NONE => Some((a as i128 - s as i128) / 1_000_000),
            _ => None,
        };
        common::skip_notice(&format!(
            "tams boundary: first buffer at TAMS Output, TAI ns: video {:?}, audio {:?}, \
             audio pts ns {:?}; segment 1 starts {:?}; audio arrival minus segment 1 start: {:?} ms",
            Some(first.video_arrival_tai).filter(|v| *v != NONE),
            Some(first.audio_arrival_tai).filter(|v| *v != NONE),
            Some(first.audio_pts).filter(|v| *v != NONE),
            seg1_start,
            lag_ms
        ));
        for (i, (tr, _, bytes)) in segs.iter().enumerate() {
            if let Ok(dir) = std::env::var("TAMS_TEST_DUMP") {
                std::fs::write(format!("{}/seg{}.ts", dir, i), bytes).unwrap();
            }
            let (video, audio, frames) = tracks_and_frames(bytes);
            let (video_packets, audio_packets) = ts_packet_counts(bytes);
            common::skip_notice(&format!(
                "tams boundary: segment {} {}: video packets {}, audio packets {}, decoded frames {}",
                i, tr, video_packets, audio_packets, frames
            ));
            // The first segment may open before the audio caps are known.
            assert!(
                video && (audio || i == 0),
                "segment {} {} lacks a track (video {}, audio {})",
                i,
                tr,
                video,
                audio
            );
            let claimed = end_ns(tr) - timerange_start_ns(tr);
            assert_eq!(
                frames * FRAME_NS,
                claimed,
                "segment {} holds {} frames",
                tr,
                frames
            );
        }
    }

    /// MP4 segments are cut the same way, each one a complete file.
    #[test]
    fn mp4_segments_are_complete_files() {
        if !required() || !common::plugins_available(&["mp4mux", "qtdemux"]) {
            return;
        }
        const FRAME_NS: u64 = 20_000_000;
        let segs = run_in(false, 3_000, "mp4");
        assert!(segs.len() >= 4, "too few segments: {}", segs.len());
        for pair in segs.windows(2) {
            assert_eq!(end_ns(&pair[0].0), timerange_start_ns(&pair[1].0));
        }
        for (tr, age, bytes) in segs.iter().skip(2) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("segment.mp4");
            std::fs::write(&path, bytes).unwrap();
            let pipeline = file_pipeline(
                &path,
                "qtdemux ! h264parse ! avdec_h264 ! fakesink name=out sync=false",
            );
            let frames = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let counted = frames.clone();
            pipeline
                .by_name("out")
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
            play_or_panic(&pipeline);
            let ended = wait_for_eos(&pipeline, Duration::from_secs(10));
            pipeline.set_state(gst::State::Null).unwrap();
            assert!(ended, "reading segment {} never reached EOS", tr);
            let frames = frames.load(std::sync::atomic::Ordering::Relaxed);
            let claimed = end_ns(tr) - timerange_start_ns(tr);
            assert_eq!(
                frames * FRAME_NS,
                claimed,
                "segment {} holds {} frames",
                tr,
                frames
            );
            assert!(
                *age < 500_000_000,
                "segment {} registered {} ms late",
                tr,
                age / 1_000_000
            );
        }
    }
}

/// Two labelled audio pairs in one MPEG-TS flow: each pair has its own fixed
/// PID with its language in the TS, and the flow collects one member flow per
/// track, mapped to its PID, with the audio `essence_parameters` TAMS requires.
mod audio_pairs {
    use super::*;

    /// Stereo AAC at 48 kHz from a tone of `freq` Hz into `target`.
    fn feed_pair(pipeline: &gst::Pipeline, target: &gst::Element, freq: f64) {
        let src = gst::ElementFactory::make("audiotestsrc")
            // About 4.3 s: several 1 s segments.
            .property("num-buffers", 200i32)
            .property("samplesperbuffer", 1024i32)
            .property("freq", freq)
            .property("is-live", true)
            .build()
            .unwrap();
        let conv = gst::ElementFactory::make("audioconvert").build().unwrap();
        let resample = gst::ElementFactory::make("audioresample").build().unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("rate", 48000i32)
                    .field("channels", 2i32)
                    .build(),
            )
            .build()
            .unwrap();
        let enc = gst::ElementFactory::make("avenc_aac").build().unwrap();
        pipeline
            .add_many([&src, &conv, &resample, &caps, &enc])
            .unwrap();
        gst::Element::link_many([&src, &conv, &resample, &caps, &enc, target]).unwrap();
    }

    /// `(PID, language)` of each audio stream `tsdemux` finds in `ts`.
    fn audio_streams(ts: &[u8]) -> Vec<(u32, Option<String>)> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), ts).unwrap();
        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("filesrc")
            .property("location", file.path().to_str().unwrap())
            .build()
            .unwrap();
        let demux = gst::ElementFactory::make("tsdemux").build().unwrap();
        pipeline.add_many([&src, &demux]).unwrap();
        src.link(&demux).unwrap();
        let found = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = found.clone();
        demux.connect_pad_added(move |demux, pad| {
            let Some(pipeline) = demux.parent().and_then(|p| p.downcast::<gst::Bin>().ok()) else {
                return;
            };
            // tsdemux names pads `audio_<program>_<pid in hex>`.
            let name = pad.name();
            let pid = name
                .rsplit('_')
                .next()
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .unwrap_or(0);
            if name.starts_with("audio") {
                seen.lock().unwrap().push((pid, None));
                // The language comes as a tag event after the pad is added.
                let seen = seen.clone();
                pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                    if let Some(gst::PadProbeData::Event(e)) = info.data.as_ref() {
                        if let gst::EventView::Tag(t) = e.view() {
                            if let Some(lang) = t.tag().get::<gst::tags::LanguageCode>() {
                                for s in seen.lock().unwrap().iter_mut() {
                                    if s.0 == pid {
                                        s.1 = Some(lang.get().to_string());
                                    }
                                }
                            }
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
            }
            // `async=false`: tsdemux feeds every pad from one thread, so a
            // sink that blocks it in preroll must not hold the pipeline back
            // waiting for another pad's sink (#1755).
            let sink = gst::ElementFactory::make("fakesink")
                .property("async", false)
                .build()
                .unwrap();
            pipeline.add(&sink).unwrap();
            sink.sync_state_with_parent().unwrap();
            pad.link(&sink.static_pad("sink").unwrap()).unwrap();
        });
        pipeline.set_state(gst::State::Playing).unwrap();
        let ended = wait_for_eos(&pipeline, Duration::from_secs(10));
        // Where each element stands, for a demux that hung.
        let states: Vec<_> = pipeline
            .children()
            .iter()
            .map(|e| (e.name(), e.current_state(), e.pending_state()))
            .collect();
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(
            ended,
            "demuxing a segment never reached EOS: found {:?}, states {:?}",
            found.lock().unwrap(),
            states
        );
        let mut found = found.lock().unwrap().clone();
        found.sort();
        found
    }

    #[test]
    fn labelled_pairs_get_pids_languages_and_member_flows() {
        if !plugins_available() || !common::plugins_available(&["capsfilter", "tsdemux"]) {
            return;
        }
        let runtime = runtime();
        let (gateway, _registered, segments, flows) = stub_gateway::start_recording(&runtime);

        let pipeline = gst::Pipeline::new();
        let tams = add_tams_output_props(
            &pipeline,
            "tams_pairs",
            &[
                ("gateway_url", PropertyValue::String(gateway)),
                ("segment_duration_ms", PropertyValue::UInt(1000)),
                ("container", PropertyValue::String("mpegts".into())),
                ("num_video_tracks", PropertyValue::UInt(0)),
                ("num_audio_tracks", PropertyValue::UInt(2)),
                ("audio_labels", PropertyValue::String("PGM, IS".into())),
                ("audio_languages", PropertyValue::String("swe,eng".into())),
                ("label", PropertyValue::String("Cam 1".into())),
            ],
        );
        feed_pair(&pipeline, &tams.input("audio_input_0"), 440.0);
        feed_pair(&pipeline, &tams.input("audio_input_1"), 880.0);
        tams.run_setups(&runtime);

        pipeline.set_state(gst::State::Playing).unwrap();
        let reached_eos = wait_for_eos(&pipeline, Duration::from_secs(30));
        // Let the uploads land.
        std::thread::sleep(Duration::from_millis(500));
        pipeline.set_state(gst::State::Null).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let segments = segments.lock().unwrap().clone();
        let flows = flows.lock().unwrap().clone();
        runtime.shutdown_background();
        assert!(reached_eos, "pipeline never reached EOS");

        // Each pair is on its fixed PID, with its language, in every segment.
        // The two sources start and end independently, so the first and the
        // last segment may lack one; a track that is missing must not move
        // the other's PID. The segments between carry both.
        // (tsdemux reports the ISO 639-2 codes as ISO 639-1.)
        let both = vec![
            (0x42, Some("sv".to_string())),
            (0x43, Some("en".to_string())),
        ];
        assert!(segments.len() >= 3, "too few segments: {}", segments.len());
        for (i, (tr, bytes)) in segments.iter().enumerate() {
            let streams = audio_streams(bytes);
            // Diagnostics for #1596, on every run: which segment has which
            // audio PIDs, so a macOS failure names the segment index.
            common::skip_notice(&format!(
                "tams audio pairs: segment {} of {} {}: audio streams {:?}",
                i,
                segments.len(),
                tr,
                streams
            ));
            if i == 0 || i == segments.len() - 1 {
                assert!(
                    !streams.is_empty() && streams.iter().all(|s| both.contains(s)),
                    "segment {}: {:?}",
                    tr,
                    streams
                );
            } else {
                assert_eq!(streams, both, "segment {}", tr);
            }
        }

        let id = |suffix: &str| {
            uuid::Uuid::new_v5(
                &uuid::Uuid::from_u128(0x7a3f_2b10_5c84_4e6d_9f12_a8b7_c6d5_e4f3),
                format!("{}:{}", tams.instance_id, suffix).as_bytes(),
            )
            .to_string()
        };
        let last_put = |flow: &str| {
            flows
                .iter()
                .rposition(|f| f["id"] == flow)
                .map(|i| (i, flows[i].clone()))
                .unwrap_or_else(|| panic!("flow {} never registered: {:#?}", flow, flows))
        };
        let (mux_at, mux) = last_put(&id("mux"));
        for (k, (role, lang, pid)) in [("PGM", "swe", 0x42), ("IS", "eng", 0x43)]
            .into_iter()
            .enumerate()
        {
            let (at, member) = last_put(&id(&format!("mux-audio-{}", k)));
            assert!(
                at < mux_at,
                "member {} registered after the muxed flow",
                role
            );
            assert_eq!(member["format"], "urn:x-nmos:format:audio");
            assert_eq!(member["codec"], "audio/aac");
            // Segment-less: no container or mapping of its own; the mapping
            // is on the collection item.
            assert!(member.get("container").is_none(), "{}", member);
            assert!(member.get("container_mapping").is_none(), "{}", member);
            assert_eq!(member["label"], format!("Cam 1 ({})", role));
            assert_eq!(member["tags"]["audio_label"], role);
            assert_eq!(member["tags"]["audio_language"], lang);
            assert_eq!(
                member["essence_parameters"],
                serde_json::json!({
                    "sample_rate": 48000,
                    "channels": 2,
                    "codec_parameters": { "coded_frame_size": 1024, "mp4_oti": 2 }
                })
            );
            let mapping = serde_json::json!({
                "track_index": k,
                "format_track_index": k,
                "mp2ts_container": { "pid": pid },
                "audio_track": { "channel_range": "0_1" }
            });
            assert_eq!(
                mux["flow_collection"][k],
                serde_json::json!({ "id": id(&format!("mux-audio-{}", k)), "role": role, "container_mapping": mapping })
            );
        }
        assert_eq!(mux["flow_collection"].as_array().unwrap().len(), 2);
        assert_eq!(mux["format"], "urn:x-nmos:format:multi");
    }

    /// Languages of the audio streams `qtdemux` finds in an MP4 segment, as
    /// ISO 639-2/T codes.
    fn mp4_languages(mp4: &[u8]) -> Vec<String> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), mp4).unwrap();
        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("filesrc")
            .property("location", file.path().to_str().unwrap())
            .build()
            .unwrap();
        let demux = gst::ElementFactory::make("qtdemux").build().unwrap();
        pipeline.add_many([&src, &demux]).unwrap();
        src.link(&demux).unwrap();
        let found = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = found.clone();
        demux.connect_pad_added(move |demux, pad| {
            let Some(pipeline) = demux.parent().and_then(|p| p.downcast::<gst::Bin>().ok()) else {
                return;
            };
            let seen = seen.clone();
            pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                if let Some(gst::PadProbeData::Event(e)) = info.data.as_ref() {
                    if let gst::EventView::Tag(t) = e.view() {
                        if let Some(lang) = t.tag().get::<gst::tags::LanguageCode>() {
                            let code =
                                gstreamer_tag::language_codes::language_code_iso_639_2t(lang.get())
                                    .map(|c| c.to_string())
                                    .unwrap_or_else(|| lang.get().to_string());
                            let mut seen = seen.lock().unwrap();
                            if !seen.contains(&code) {
                                seen.push(code);
                            }
                        }
                    }
                }
                gst::PadProbeReturn::Ok
            });
            // `async=false`: qtdemux feeds every pad from one thread, so a
            // sink that blocks it in preroll must not hold the pipeline back
            // waiting for another pad's sink (#1755).
            let sink = gst::ElementFactory::make("fakesink")
                .property("async", false)
                .build()
                .unwrap();
            pipeline.add(&sink).unwrap();
            sink.sync_state_with_parent().unwrap();
            pad.link(&sink.static_pad("sink").unwrap()).unwrap();
        });
        pipeline.set_state(gst::State::Playing).unwrap();
        let ended = wait_for_eos(&pipeline, Duration::from_secs(10));
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(ended, "demuxing a segment never reached EOS");
        let found = found.lock().unwrap().clone();
        found
    }

    /// In MP4 each pair is its own audio flow: it carries the audio
    /// `essence_parameters` itself, takes its role in the multi-flow from its
    /// label, and its language is in its segments (as ISO 639-2/T, which
    /// mp4mux writes) and on its tag.
    #[test]
    fn mp4_audio_flows_get_parameters_roles_and_languages() {
        if !plugins_available() || !common::plugins_available(&["capsfilter", "mp4mux", "qtdemux"])
        {
            return;
        }
        let runtime = runtime();
        let (gateway, registered, segments, flows) = stub_gateway::start_recording(&runtime);

        let pipeline = gst::Pipeline::new();
        let tams = add_tams_output_props(
            &pipeline,
            "tams_mp4_pairs",
            &[
                ("gateway_url", PropertyValue::String(gateway)),
                ("segment_duration_ms", PropertyValue::UInt(1000)),
                ("container", PropertyValue::String("mp4".into())),
                ("num_video_tracks", PropertyValue::UInt(0)),
                ("num_audio_tracks", PropertyValue::UInt(2)),
                ("audio_labels", PropertyValue::String("PGM,IS".into())),
                // German as ISO 639-2/B: the MP4 flow says 639-2/T.
                ("audio_languages", PropertyValue::String("ger,eng".into())),
                ("label", PropertyValue::String("Cam 1".into())),
            ],
        );
        feed_pair(&pipeline, &tams.input("audio_input_0"), 440.0);
        feed_pair(&pipeline, &tams.input("audio_input_1"), 880.0);
        tams.run_setups(&runtime);

        pipeline.set_state(gst::State::Playing).unwrap();
        let reached_eos = wait_for_eos(&pipeline, Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(500));
        pipeline.set_state(gst::State::Null).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let registered = registered.lock().unwrap().clone();
        let segments = segments.lock().unwrap().clone();
        let flows = flows.lock().unwrap().clone();
        runtime.shutdown_background();
        assert!(reached_eos, "pipeline never reached EOS");

        let id = |suffix: &str| {
            uuid::Uuid::new_v5(
                &uuid::Uuid::from_u128(0x7a3f_2b10_5c84_4e6d_9f12_a8b7_c6d5_e4f3),
                format!("{}:{}", tams.instance_id, suffix).as_bytes(),
            )
            .to_string()
        };
        let last_put = |flow: &str| {
            flows
                .iter()
                .rev()
                .find(|f| f["id"] == flow)
                .cloned()
                .unwrap_or_else(|| panic!("flow {} never registered: {:#?}", flow, flows))
        };
        let pairs = [("PGM", "deu"), ("IS", "eng")];
        for (k, (role, lang)) in pairs.into_iter().enumerate() {
            let flow_id = id(&format!("audio-{}", k));
            let flow = last_put(&flow_id);
            assert_eq!(flow["format"], "urn:x-nmos:format:audio");
            assert_eq!(flow["codec"], "audio/aac");
            assert_eq!(flow["container"], "video/mp4");
            assert_eq!(flow["label"], format!("Cam 1 ({})", role));
            assert_eq!(flow["tags"]["audio_label"], role);
            assert_eq!(flow["tags"]["audio_language"], lang);
            assert_eq!(
                flow["essence_parameters"],
                serde_json::json!({
                    "sample_rate": 48000,
                    "channels": 2,
                    "codec_parameters": { "coded_frame_size": 1024, "mp4_oti": 2 }
                }),
                "{}",
                role
            );
            assert!(
                registered.iter().any(|(f, _)| *f == flow_id),
                "no segment on the {} flow",
                role
            );
        }

        let multi = last_put(&id("mux"));
        assert_eq!(multi["format"], "urn:x-nmos:format:multi");
        let roles: Vec<_> = multi["flow_collection"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["id"].as_str().unwrap().to_string(), m["role"].clone()))
            .collect();
        assert_eq!(
            roles,
            [(id("audio-0"), "PGM".into()), (id("audio-1"), "IS".into())]
        );

        // Each segment is one pair's; together they carry both languages.
        let mut languages = Vec::new();
        for (tr, bytes) in &segments {
            let found = mp4_languages(bytes);
            assert_eq!(found.len(), 1, "segment {}: {:?}", tr, found);
            if !languages.contains(&found[0]) {
                languages.push(found[0].clone());
            }
        }
        languages.sort();
        assert_eq!(languages, ["deu", "eng"]);
    }
}

/// TAMS flow ids derive from the block id, and block ids are only unique
/// within a Strom flow: two running flows with a TAMS Output of the same id on
/// one gateway would write into the same TAMS flows. The second flow must fail
/// to start, and must start once the first one has stopped. With a `tams_key`
/// the ids derive from the key instead, so the same holds for blocks of any id.
mod flow_claims {
    use super::*;
    use strom_types::Flow;

    const BLOCK_ID: &str = "tams_claim_cam";

    /// Two flows collide on their TAMS flows only through a shared
    /// `tams_key`: without one the ids derive from the flow id too.
    const SHARED_KEY: &str = "tams-claim-shared";

    fn flow_with_tams_output(name: &str, gateway_url: &str) -> Flow {
        flow_with_keyed_tams_output(name, gateway_url, BLOCK_ID, Some(SHARED_KEY))
    }

    fn flow_with_keyed_tams_output(
        name: &str,
        gateway_url: &str,
        block_id: &str,
        tams_key: Option<&str>,
    ) -> Flow {
        let mut flow = Flow::new(name);
        let mut props: HashMap<String, PropertyValue> = [
            ("gateway_url", PropertyValue::String(gateway_url.into())),
            ("container", PropertyValue::String("mpegts".into())),
            ("num_video_tracks", PropertyValue::UInt(0)),
            ("num_audio_tracks", PropertyValue::UInt(1)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        if let Some(key) = tams_key {
            props.insert("tams_key".to_string(), PropertyValue::String(key.into()));
        }
        flow.blocks.push(strom_types::BlockInstance {
            id: block_id.to_string(),
            block_definition_id: "builtin.tams_output".to_string(),
            name: None,
            properties: props,
            position: strom_types::block::Position { x: 0.0, y: 0.0 },
            runtime_data: None,
            computed_external_pads: None,
        });
        flow
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tams_second_flow_with_same_tams_key_fails_until_first_stops() {
        gst::init().unwrap();
        common::init_static_plugins();
        if !plugins_available() {
            return;
        }
        let state = common::state::new();
        // A gateway of its own, so no other test's flows hold a claim on it.
        let gateway = format!(
            "http://127.0.0.1:9/claims-{}",
            uuid::Uuid::new_v4().simple()
        );

        let first = flow_with_tams_output("tams_claim_first", &gateway);
        let second = flow_with_tams_output("tams_claim_second", &gateway);
        let (first_id, second_id) = (first.id, second.id);
        state.upsert_flow(first).await.expect("upsert first");
        state.upsert_flow(second).await.expect("upsert second");

        state
            .start_flow(&first_id)
            .await
            .expect("first flow starts");

        let err = state
            .start_flow(&second_id)
            .await
            .expect_err("a second flow writing the same TAMS flows must not start");
        let msg = err.to_string();
        assert!(
            msg.contains(&first_id.to_string()) && msg.contains(BLOCK_ID),
            "the error names the flow and block that hold the TAMS flow: {msg}"
        );

        state.stop_flow(&first_id).await.expect("stop first");
        state
            .start_flow(&second_id)
            .await
            .expect("second flow starts once the first has stopped");
        state.stop_flow(&second_id).await.expect("stop second");
    }

    /// After its pipeline has stopped, a flow's uploader still sends its queue
    /// and final segment. Until it has, the TAMS flows are still written, and
    /// another flow must not claim them: it would be a second writer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tams_claims_are_held_until_the_uploader_has_finished() {
        use strom::tams::flow_claims::Writer;

        gst::init().unwrap();
        common::init_static_plugins();
        if !plugins_available() {
            return;
        }
        let state = common::state::new();
        let gateway = format!(
            "http://127.0.0.1:9/claims-drain-{}",
            uuid::Uuid::new_v4().simple()
        );
        // A block id and TAMS key of their own: claims hold across gateways,
        // so another test's flows with the same key would hold these TAMS
        // flows. The two flows collide through the shared key.
        let block = format!("tams_claim_drain_{}", uuid::Uuid::new_v4().simple());
        let first =
            flow_with_keyed_tams_output("tams_claim_drain_first", &gateway, &block, Some(&block));
        let second =
            flow_with_keyed_tams_output("tams_claim_drain_second", &gateway, &block, Some(&block));
        let (first_id, second_id) = (first.id, second.id);
        state.upsert_flow(first).await.expect("upsert first");
        state.upsert_flow(second).await.expect("upsert second");
        state
            .start_flow(&first_id)
            .await
            .expect("first flow starts");

        // An uploader of the first flow, still flushing after its pipeline
        // has stopped.
        let flushing = Writer::new(first_id);
        let stopping = {
            let state = state.app();
            tokio::spawn(async move { state.stop_flow(&first_id).await })
        };
        // The pipeline is gone from the running set at once; its teardown
        // goes on.
        let t0 = Instant::now();
        while state.pipelines_read().await.contains_key(&first_id)
            && t0.elapsed() < Duration::from_secs(10)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!stopping.is_finished(), "stop waits for the uploader");
        state
            .start_flow(&second_id)
            .await
            .expect_err("the first flow's uploader still writes the TAMS flows");

        drop(flushing);
        stopping
            .await
            .expect("stop task")
            .expect("first flow stops");
        state
            .start_flow(&second_id)
            .await
            .expect("second flow starts once the uploader has finished");
        state.stop_flow(&second_id).await.expect("stop second");
    }

    /// A flow stopped and started again at once: the new run takes the claims
    /// over while the old run's teardown still waits for its uploader. That
    /// teardown must not release the new run's claims (another flow could
    /// then write the same TAMS flows) nor wait for the new run's uploaders.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tams_restart_keeps_the_new_runs_claims() {
        use strom::tams::flow_claims::Writer;

        gst::init().unwrap();
        common::init_static_plugins();
        if !plugins_available() {
            return;
        }
        let state = common::state::new();
        let gateway = format!(
            "http://127.0.0.1:9/claims-restart-{}",
            uuid::Uuid::new_v4().simple()
        );
        let block = format!("tams_claim_restart_{}", uuid::Uuid::new_v4().simple());
        let first =
            flow_with_keyed_tams_output("tams_claim_restart_first", &gateway, &block, Some(&block));
        let other =
            flow_with_keyed_tams_output("tams_claim_restart_other", &gateway, &block, Some(&block));
        let (first_id, other_id) = (first.id, other.id);
        state.upsert_flow(first).await.expect("upsert first");
        state.upsert_flow(other).await.expect("upsert other");
        state.start_flow(&first_id).await.expect("first run starts");

        // An uploader of the first run, still flushing after its pipeline has
        // stopped.
        let flushing = Writer::new(first_id);
        let stopping = {
            let state = state.app();
            tokio::spawn(async move { state.stop_flow(&first_id).await })
        };
        let t0 = Instant::now();
        while state.pipelines_read().await.contains_key(&first_id)
            && t0.elapsed() < Duration::from_secs(10)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!stopping.is_finished(), "stop waits for the uploader");

        // The same flow starts again while the old run is torn down, and
        // its new run counts a writer of its own.
        state
            .start_flow(&first_id)
            .await
            .expect("second run starts");
        let new_writer = Writer::new(first_id);

        drop(flushing);
        let stopped = tokio::time::timeout(Duration::from_secs(3), stopping)
            .await
            .expect("the old teardown does not wait for the new run's writer");
        stopped.expect("stop task").expect("first run stops");

        state
            .start_flow(&other_id)
            .await
            .expect_err("the second run still holds the TAMS flows");

        drop(new_writer);
        state.stop_flow(&first_id).await.expect("stop second run");
        state
            .start_flow(&other_id)
            .await
            .expect("the other flow starts once the flow has stopped");
        state.stop_flow(&other_id).await.expect("stop other");
    }

    /// A product that creates a new Strom flow, with new random block ids, for
    /// each run (Open Live on every activation) keeps writing to the same TAMS
    /// flows by setting the same `tams_key`: while the old run is up, the new
    /// one is refused because it would write the same TAMS flows; once the old
    /// run has stopped, the new one starts and writes them. A block with the
    /// same id but another key writes other flows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tams_key_keeps_tams_flows_across_new_block_ids() {
        use strom::blocks::builtin::tams_output::tams_id_key;

        gst::init().unwrap();
        common::init_static_plugins();
        if !plugins_available() {
            return;
        }
        let state = common::state::new();
        let gateway = format!(
            "http://127.0.0.1:9/claims-key-{}",
            uuid::Uuid::new_v4().simple()
        );
        let key = format!("prod-{}/cam1", uuid::Uuid::new_v4().simple());
        let (old_block, new_block) = ("cam_run1_7f3a", "cam_run2_c91e");

        let old_run = flow_with_keyed_tams_output("tams_key_run1", &gateway, old_block, Some(&key));
        let new_run = flow_with_keyed_tams_output("tams_key_run2", &gateway, new_block, Some(&key));
        // Same block id as the old run, another key: other TAMS flows.
        let other_key = flow_with_keyed_tams_output(
            "tams_key_other",
            &gateway,
            old_block,
            Some(&format!("{key}-other")),
        );
        // Both runs derive their TAMS ids from the key, not their block ids.
        let block_props = |f: &Flow| f.blocks[0].properties.clone();
        assert_eq!(
            tams_id_key(old_block, &block_props(&old_run)),
            tams_id_key(new_block, &block_props(&new_run))
        );
        let (old_id, new_id, other_id) = (old_run.id, new_run.id, other_key.id);
        state.upsert_flow(old_run).await.expect("upsert old run");
        state.upsert_flow(new_run).await.expect("upsert new run");
        state
            .upsert_flow(other_key)
            .await
            .expect("upsert other key");

        state.start_flow(&old_id).await.expect("old run starts");
        state
            .start_flow(&other_id)
            .await
            .expect("same block id, other key: other TAMS flows");

        let err = state
            .start_flow(&new_id)
            .await
            .expect_err("a new run with the same key writes the same TAMS flows");
        let msg = err.to_string();
        assert!(
            msg.contains(&old_id.to_string()) && msg.contains(old_block),
            "the error names the old run and its block: {msg}"
        );

        // Restart: the old run stops, the new run takes its TAMS flows over.
        state.stop_flow(&old_id).await.expect("stop old run");
        state
            .start_flow(&new_id)
            .await
            .expect("new run starts once the old run has stopped");
        state.stop_flow(&new_id).await.expect("stop new run");
        state.stop_flow(&other_id).await.expect("stop other key");
        for k in [key.clone(), format!("{key}-other")] {
            let _ = std::fs::remove_dir_all(strom::blocks::builtin::tams_output::segment_dir(
                &gateway, &k, "mux",
            ));
        }
    }
}

/// Parked segments are uploaded by the server-wide drainer after their flow
/// has stopped: the store is down while the flow runs, comes up after it
/// stopped, and every parked segment reaches it.
mod parked_drain {
    use super::*;
    use axum::extract::{Path as P, State};
    use axum::routing::{post, put};
    use axum::{Json, Router};
    use std::sync::{Arc, Mutex};

    type Registered = Arc<Mutex<Vec<(String, String)>>>;

    /// A store on `addr` that accepts everything and records registrations.
    fn start_store(runtime: &tokio::runtime::Runtime, addr: std::net::SocketAddr) -> Registered {
        let registered: Registered = Arc::default();
        let base = format!("http://{}", addr);
        let app = Router::new()
            .route("/flows/{id}", put(|| async { axum::http::StatusCode::CREATED }))
            .route(
                "/flows/{id}/storage",
                post(move |P(id): P<String>| {
                    let base = base.clone();
                    async move {
                        Json(serde_json::json!({ "media_objects": [{
                            "object_id": format!("{}-{}", id, uuid::Uuid::new_v4()),
                            "put_url": { "url": format!("{}/upload", base), "content-type": "video/mp2t" }
                        }]}))
                    }
                }),
            )
            .route("/upload", put(|| async { axum::http::StatusCode::OK }))
            .route(
                "/flows/{id}/segments",
                axum::routing::get(|| async { Json(serde_json::json!([])) }).post(
                    |State(r): State<Registered>,
                     P(id): P<String>,
                     Json(body): Json<serde_json::Value>| async move {
                        let tr = body["timerange"].as_str().unwrap_or_default().to_string();
                        r.lock().unwrap().push((id, tr));
                        axum::http::StatusCode::CREATED
                    },
                ),
            )
            .with_state(registered.clone());
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind(addr))
            .expect("bind the store on its old port");
        runtime.spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        registered
    }

    fn sidecars(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".meta"))
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn parked_segments_are_uploaded_after_the_flow_stopped() {
        if !plugins_available() {
            eprintln!("skipping: GStreamer plugins missing");
            return;
        }
        gst::init().unwrap();
        let runtime = runtime();
        // A port nothing listens on while the flow runs. No test beside this
        // one is handed it before the store binds it (#1711).
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], common::tcp_listener_port()));
        let gateway = format!("http://{}", addr);

        let pipeline = gst::Pipeline::new();
        let mut out = add_tams_output_to(&pipeline, "tams_drain", &gateway, 1);
        feed_audio(&pipeline, &out.input("audio_input_0"), -1);
        out.run_setups(&runtime);
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(3500));
        for drain in out.ctx.take_stop_drains() {
            drain();
        }
        pipeline.set_state(gst::State::Null).unwrap();
        out.release_elements();
        drop(pipeline);

        // Every segment is parked once the uploader has given up on the last.
        let dir = out.segment_dir();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let segs = out.segments().len();
            if segs >= 2 && sidecars(&dir) == segs {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "segments not parked: {} files, {} sidecars: {:?}",
                segs,
                sidecars(&dir),
                std::fs::read_dir(&dir).map(|rd| rd
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name())
                    .collect::<Vec<_>>())
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        let parked = out.segments().len();
        assert!(dir.join(strom::tams::drain::MANIFEST_FILE).exists());

        // The store comes up; nothing runs the flow any more.
        let registered = start_store(&runtime, addr);
        {
            let _guard = runtime.enter();
            strom::tams::drain::start(EventBroadcaster::with_capacity(16));
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while !out.segments().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(out.segments().is_empty(), "parked segments left");
        assert_eq!(registered.lock().unwrap().len(), parked);
        runtime.shutdown_background();
    }
}

/// MPEG-TS segments carry the flow time (TAMS app note 0002, #1536): the PTS
/// and DTS of a segment are the flow's timestamp at 90 kHz modulo 2^33, so the
/// first video PTS matches the start of the segment's `timerange`, and the
/// segment is registered with the `ts_offset` that puts it back on the
/// timeline. Before, the PTS was the flow's running time plus the muxer's own
/// base, and no `ts_offset` was sent.
pub(crate) mod ts_timeline {
    use super::*;

    /// 2^33: the 33-bit PTS counter.
    const WRAP: u64 = 1 << 33;
    const VIDEO_PID: u16 = 0x41;
    const AUDIO_PID: u16 = 0x42;
    /// One video frame at 50 fps, and one AAC frame at 48 kHz (and 1 ms for
    /// rounding), in 90 kHz ticks.
    const VIDEO_FRAME: u64 = 1_800;
    const AUDIO_FRAME: u64 = 1_920 + 90;

    fn required() -> bool {
        plugins_available() && common::plugins_available(&["videotestsrc", "x264enc", "capsfilter"])
    }

    /// The PTS and DTS of every PES packet in `ts`, in file order, read from
    /// the PES headers (33 bits each) without a demuxer, which would rebase
    /// them: `(pid, pts, dts)`.
    pub(crate) fn pes_timestamps(ts: &[u8]) -> Vec<(u16, u64, Option<u64>)> {
        let read = |b: &[u8]| {
            (((b[0] as u64 >> 1) & 7) << 30)
                | ((b[1] as u64) << 22)
                | ((b[2] as u64 >> 1) << 15)
                | ((b[3] as u64) << 7)
                | (b[4] as u64 >> 1)
        };
        let mut found = Vec::new();
        for p in ts.as_chunks::<188>().0 {
            assert_eq!(p[0], 0x47, "lost sync");
            let pid = ((p[1] as u16 & 0x1f) << 8) | p[2] as u16;
            // Starts a PES packet, and has a payload.
            if p[1] & 0x40 == 0 || p[3] & 0x10 == 0 {
                continue;
            }
            let at = if p[3] & 0x20 != 0 {
                5 + p[4] as usize
            } else {
                4
            };
            if at + 14 > 188 || p[at..at + 3] != [0, 0, 1] || p[at + 7] >> 6 < 2 {
                continue;
            }
            let pts = read(&p[at + 9..at + 14]);
            let dts = (p[at + 7] >> 6 == 3).then(|| read(&p[at + 14..at + 19]));
            found.push((pid, pts, dts));
        }
        found
    }

    /// How many PES packets each PID carries in `ts`, by PID.
    pub(crate) fn pes_per_pid(ts: &[u8]) -> std::collections::BTreeMap<u16, usize> {
        let mut counts = std::collections::BTreeMap::new();
        for (pid, _, _) in pes_timestamps(ts) {
            *counts.entry(pid).or_insert(0) += 1;
        }
        counts
    }

    /// The length of the segment with timerange `tr`, and the first and last
    /// PTS of each PID in `ts`, all in 90 kHz ticks, the PTS counted from the
    /// timerange start (negative: before it).
    fn pts_spans(tr: &str, ts: &[u8]) -> String {
        let start_ns = timerange_start_ns(tr);
        let start = ticks(start_ns) % WRAP;
        let mut spans = std::collections::BTreeMap::<u16, (i64, i64)>::new();
        for (pid, pts, _) in pes_timestamps(ts) {
            let after = pts.wrapping_sub(start) % WRAP;
            let at = if after < WRAP / 2 {
                after as i64
            } else {
                after as i64 - WRAP as i64
            };
            let span = spans.entry(pid).or_insert((at, at));
            *span = (span.0.min(at), span.1.max(at));
        }
        format!(
            "{} ticks long; first and last PTS per PID, from its start: {:?}",
            ticks(timerange_end_ns(tr) - start_ns),
            spans
        )
    }

    /// The first PES packet of `pid`. `what` names the segment (index and
    /// timerange) in the failure message, which also lists the PES packets per
    /// PID the segment does have (#1596: macOS segments came without PID 0x42
    /// and the message did not say which one).
    fn first(ts: &[u8], pid: u16, what: &str) -> (u64, Option<u64>) {
        pes_timestamps(ts)
            .into_iter()
            .find(|(p, _, _)| *p == pid)
            .map(|(_, pts, dts)| (pts, dts))
            .unwrap_or_else(|| {
                panic!(
                    "{}: no PES packet on PID {:#x}; PES packets per PID in it: {:?}",
                    what,
                    pid,
                    pes_per_pid(ts)
                )
            })
    }

    /// Distance between two 33-bit timestamps, the short way round.
    fn apart(a: u64, b: u64) -> u64 {
        let d = a.wrapping_sub(b) % WRAP;
        d.min(WRAP - d)
    }

    /// 90 kHz ticks of a time in nanoseconds.
    fn ticks(ns: u64) -> u64 {
        (ns as u128 * 90_000 / 1_000_000_000) as u64
    }

    /// Live AAC at 48 kHz from `audiotestsrc` into `target`, until the pipeline
    /// stops. The rate is pinned because `AUDIO_FRAME` is one AAC frame at
    /// 48 kHz. With no caps, `audiotestsrc` fixates to GStreamer's default rate
    /// of 44.1 kHz, which `avenc_aac` accepts; a frame is then 1024 / 44100 s,
    /// about 2090 ticks, and the first audio PTS after a segment boundary can
    /// be up to that far from it, over the bound (#1579). `feed_audio` is left
    /// as it is for the tests that do not bound frame timing.
    fn feed_audio_48k(pipeline: &gst::Pipeline, target: &gst::Element) {
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .build()
            .expect("audiotestsrc");
        let rate = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("rate", 48_000i32)
                    .build(),
            )
            .build()
            .unwrap();
        let conv = gst::ElementFactory::make("audioconvert").build().unwrap();
        let resample = gst::ElementFactory::make("audioresample").build().unwrap();
        let enc = gst::ElementFactory::make("avenc_aac")
            .build()
            .expect("avenc_aac");
        pipeline
            .add_many([&src, &rate, &conv, &resample, &enc])
            .unwrap();
        gst::Element::link_many([&src, &rate, &conv, &resample, &enc, target]).unwrap();
    }

    /// Live H.264 with B-frames and AAC for about 4 s in 500 ms segments:
    /// every registered segment as `(timerange, ts_offset, bytes)`.
    fn record() -> Vec<(String, Option<String>, axum::body::Bytes)> {
        let runtime = runtime();
        let (gateway, segments, offsets) = stub_gateway::start_with_ts_offsets(&runtime);
        let pipeline = gst::Pipeline::new();
        let mut out = add_tams_output_props(
            &pipeline,
            "tams_ts",
            &[
                ("gateway_url", PropertyValue::String(gateway)),
                ("segment_duration_ms", PropertyValue::UInt(500)),
                ("container", PropertyValue::String("mpegts".into())),
                ("num_video_tracks", PropertyValue::UInt(1)),
                ("num_audio_tracks", PropertyValue::UInt(1)),
            ],
        );
        let src = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 160)
                    .field("height", 90)
                    .field("framerate", gst::Fraction::new(50, 1))
                    .build(),
            )
            .build()
            .unwrap();
        let enc = x264_with_bframes();
        pipeline.add_many([&src, &caps, &enc]).unwrap();
        gst::Element::link_many([&src, &caps, &enc]).unwrap();
        enc.link(&out.input("video_input_0")).unwrap();
        feed_audio_48k(&pipeline, &out.input("audio_input_0"));

        out.run_setups(&runtime);
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(4_000));
        let error = bus_error(&pipeline);
        for drain in out.ctx.take_stop_drains() {
            drain();
        }
        pipeline.set_state(gst::State::Null).unwrap();
        out.release_elements();
        drop(pipeline);
        std::thread::sleep(Duration::from_millis(500));
        let bytes = segments.lock().unwrap().clone();
        let offsets = offsets.lock().unwrap().clone();
        runtime.shutdown_background();
        assert_eq!(error, None, "the pipeline posted an error");
        let segs: Vec<_> = bytes
            .into_iter()
            .map(|(tr, b)| {
                let off = offsets
                    .iter()
                    .find(|(t, _)| *t == tr)
                    .and_then(|(_, o)| o.clone());
                (tr, off, b)
            })
            .collect();
        // Diagnostics for #1596 and #1875, written on every run (stderr handle,
        // so a passing run shows them too): each segment's PES packets per PID,
        // so a failure on macOS says which segment lacked which PID, then its
        // length and each PID's first and last PTS, so it says where the media
        // of each essence stopped.
        for (i, (tr, _, b)) in segs.iter().enumerate() {
            common::skip_notice(&format!(
                "tams ts_timeline: segment {} {}: PES packets per PID (0x41 video, 0x42 audio) {:?}",
                i,
                tr,
                pes_per_pid(b)
            ));
            common::skip_notice(&format!(
                "tams ts_timeline: segment {} {}: {}",
                i,
                tr,
                pts_spans(tr, b)
            ));
        }
        segs
    }

    /// In every segment the first video PTS is the start of its timerange
    /// (within a frame, modulo 2^33), the first audio PTS is within an audio
    /// frame of it, the video DTS (B-frames) is just before the PTS, and the
    /// segment is registered with the `ts_offset` that gives the start back.
    /// Segment 0 may have no audio at all, and so may a last segment no longer
    /// than an audio frame.
    #[test]
    fn segment_timestamps_follow_the_timerange_and_come_with_ts_offset() {
        if !required() {
            return;
        }
        let segs = record();
        assert!(segs.len() >= 3, "too few segments: {}", segs.len());
        for (i, (tr, off, ts)) in segs.iter().enumerate() {
            let what = format!("segment {} {}", i, tr);
            let start_ns = timerange_start_ns(tr);
            let start = ticks(start_ns) % WRAP;
            let (v_pts, v_dts) = first(ts, VIDEO_PID, &what);
            assert!(
                apart(v_pts, start) <= VIDEO_FRAME,
                "{}: first video PTS {} is {} ticks from the timerange start {}",
                tr,
                v_pts,
                apart(v_pts, start),
                start
            );
            // The first segment may open before the audio caps are known: the
            // exemption of `close_at_boundary` (`audio || i == 0`, line 1844),
            // seen on macOS in job 157380447030 (#1596).
            //
            // So may the last segment, when it is no longer than an audio
            // frame. The stop cuts it where each essence has got to and drains
            // no encoder, so it can end up with the video frame at the split
            // alone: 20 ms, shorter than one AAC frame (21.3 ms), on macOS in
            // job 161118727970 (#1875). A longer last segment needs audio.
            let has_audio = pes_per_pid(ts).contains_key(&AUDIO_PID);
            let short_tail =
                i + 1 == segs.len() && ticks(timerange_end_ns(tr) - start_ns) <= AUDIO_FRAME;
            if has_audio || (i > 0 && !short_tail) {
                let (a_pts, _) = first(ts, AUDIO_PID, &what);
                assert!(
                    apart(a_pts, start) <= AUDIO_FRAME,
                    "{}: first audio PTS {} is {} ticks from the timerange start {}",
                    tr,
                    a_pts,
                    apart(a_pts, start),
                    start
                );
            } else {
                common::skip_notice(&format!(
                    "tams ts_timeline: {}: no audio, audio check not made (#1596, #1875)",
                    what
                ));
            }
            // B-frames: the first frame is decoded before it is shown, and
            // the DTS does not underflow when it is close to a rollover.
            let v_dts = v_dts.expect("video PES has a DTS");
            assert!(
                v_pts.wrapping_sub(v_dts) % WRAP <= 90_000,
                "{}: DTS {} is not just before PTS {}",
                tr,
                v_dts,
                v_pts
            );

            let off = off
                .as_deref()
                .unwrap_or_else(|| panic!("{} was registered without ts_offset", tr));
            let off_ns = strom_types::tams::parse_timestamp_signed(off).unwrap();
            // The last rollover at or before the start: a whole number of
            // 2^33 ticks (to the nanosecond rounding), less than one
            // rollover back.
            let back = start_ns as i64 - off_ns;
            assert!(
                (0..(WRAP as i64) * 100_000 / 9).contains(&back),
                "{}: ts_offset {} is not the last rollover before the start",
                tr,
                off
            );
            let rollovers = (off_ns as u128 * 90_000 + 500_000_000) / 1_000_000_000;
            assert_eq!(rollovers % WRAP as u128, 0, "{}: ts_offset {}", tr, off);
            // Object time plus ts_offset is where the segment starts.
            let placed = ticks(off_ns as u64) as i128 + v_pts as i128;
            let gap = (placed - ticks(start_ns) as i128).abs();
            assert!(
                gap <= VIDEO_FRAME as i128,
                "{}: PTS {} plus ts_offset {} is {} ticks from the start",
                tr,
                v_pts,
                off,
                gap
            );
        }
    }

    /// A segment that starts just past a rollover has its first DTS below
    /// zero, which wraps to just under 2^33; one that starts just before a
    /// rollover wraps inside. Both are real `mpegtsmux` output with B-frames,
    /// put on the timeline the way a finished fragment is.
    #[test]
    fn timestamps_wrap_at_the_rollover_with_b_frames() {
        if !required() {
            return;
        }
        let segs = record();
        let (tr, _, ts) = segs.first().expect("a segment");
        let what = format!("segment 0 {}", tr);
        let (_, was_dts) = first(ts, VIDEO_PID, &what);
        assert!(was_dts.is_some());

        // Just past a rollover: the first PTS is 0.
        let mut past = ts.to_vec();
        strom::tams::ts_rebase::rebase(&mut past, Some(VIDEO_PID), 0).unwrap();
        let (pts, dts) = first(&past, VIDEO_PID, &what);
        assert_eq!(pts, 0);
        let dts = dts.unwrap();
        // The DTS is before the PTS, so it is below zero: just under 2^33.
        assert!(dts > WRAP - 90_000, "DTS {} did not wrap", dts);
        assert!(pts.wrapping_sub(dts) % WRAP <= 90_000);
        // Audio is checked on the first segment that has any. Segment 0 may
        // open before the audio caps are known: the exemption of
        // `close_at_boundary` (`audio || i == 0`, line 1844), seen on macOS in
        // job 157380447030 (#1596).
        let (audio_i, (audio_tr, _, audio_ts)) = segs
            .iter()
            .enumerate()
            .find(|(_, (_, _, ts))| pes_per_pid(ts).contains_key(&AUDIO_PID))
            .expect("no segment has audio");
        let audio_what = format!("segment {} {}", audio_i, audio_tr);
        if audio_i > 0 {
            common::skip_notice(&format!(
                "tams ts_timeline: {}: no audio, audio rollover check made on {} (#1596)",
                what, audio_what
            ));
        }
        let mut audio_past = audio_ts.to_vec();
        strom::tams::ts_rebase::rebase(&mut audio_past, Some(VIDEO_PID), 0).unwrap();
        let (a_pts, _) = first(&audio_past, AUDIO_PID, &audio_what);
        assert!(
            apart(a_pts, 0) <= AUDIO_FRAME,
            "{}: audio PTS {}",
            audio_what,
            a_pts
        );
        for (_, p, d) in pes_timestamps(&past) {
            assert!(p < WRAP && d.is_none_or(|d| d < WRAP));
        }

        // Just before a rollover: the segment (0.5 s) crosses it.
        let mut before = ts.to_vec();
        strom::tams::ts_rebase::rebase(&mut before, Some(VIDEO_PID), WRAP - 3_600).unwrap();
        let video: Vec<u64> = pes_timestamps(&before)
            .into_iter()
            .filter(|(pid, _, _)| *pid == VIDEO_PID)
            .map(|(_, pts, _)| pts)
            .collect();
        assert_eq!(video[0], WRAP - 3_600);
        assert!(
            video.iter().any(|p| *p < 90_000),
            "no PTS wrapped past the rollover: {:?}",
            &video[..video.len().min(8)]
        );
    }
}

/// `retention_s` makes the block delete its flow's segments older than the
/// window through the store's index; without it nothing is deleted.
mod retention {
    use super::*;

    #[test]
    fn retention_deletes_behind_the_window_through_the_index() {
        if !plugins_available() || !common::plugins_available(&["tee", "queue"]) {
            return;
        }
        let runtime = runtime();
        let (gateway, registered, deleted) = stub_gateway::start_with_deletions(&runtime);

        let pipeline = gst::Pipeline::new();
        let props = |retention: Option<u64>| {
            let mut p = vec![
                ("gateway_url", PropertyValue::String(gateway.clone())),
                ("segment_duration_ms", PropertyValue::UInt(1000)),
                ("container", PropertyValue::String("mpegts".into())),
                ("num_video_tracks", PropertyValue::UInt(0)),
                ("num_audio_tracks", PropertyValue::UInt(1)),
            ];
            if let Some(r) = retention {
                p.push(("retention_s", PropertyValue::UInt(r)));
            }
            p
        };
        let rolling = add_tams_output_props(&pipeline, "tams_rolling", &props(Some(30)));
        let keeping = add_tams_output_props(&pipeline, "tams_keeping", &props(None));

        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .build()
            .unwrap();
        let conv = gst::ElementFactory::make("audioconvert").build().unwrap();
        let resample = gst::ElementFactory::make("audioresample").build().unwrap();
        let enc = gst::ElementFactory::make("avenc_aac").build().unwrap();
        let tee = gst::ElementFactory::make("tee").build().unwrap();
        let q1 = gst::ElementFactory::make("queue").build().unwrap();
        let q2 = gst::ElementFactory::make("queue").build().unwrap();
        pipeline
            .add_many([&src, &conv, &resample, &enc, &tee, &q1, &q2])
            .unwrap();
        gst::Element::link_many([&src, &conv, &resample, &enc, &tee]).unwrap();
        gst::Element::link_many([&tee, &q1, &rolling.input("audio_input_0")]).unwrap();
        gst::Element::link_many([&tee, &q2, &keeping.input("audio_input_0")]).unwrap();

        let flow_id = uuid::Uuid::new_v4();
        rolling.run_setups_in_flow(&runtime, flow_id);
        keeping.run_setups_in_flow(&runtime, flow_id);

        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(2_500));
        let error = bus_error(&pipeline);
        pipeline.set_state(gst::State::Null).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let registered = registered.lock().unwrap().clone();
        let deleted = deleted.lock().unwrap().clone();
        runtime.shutdown_background();
        assert_eq!(error, None, "the pipeline posted an error");

        let flow_of = |t: &TamsOutput| {
            uuid::Uuid::new_v5(
                &uuid::Uuid::from_u128(0x7a3f_2b10_5c84_4e6d_9f12_a8b7_c6d5_e4f3),
                format!("{}:mux", t.instance_id).as_bytes(),
            )
            .to_string()
        };
        let (rolling_flow, keeping_flow) = (flow_of(&rolling), flow_of(&keeping));
        assert!(
            deleted.iter().all(|(f, _)| *f == rolling_flow),
            "only the block with retention deletes: {:?}",
            deleted
        );
        let (_, tr) = deleted
            .first()
            .unwrap_or_else(|| panic!("no deletion request; registered {:?}", registered));
        // Everything before the cutoff, an open start, on the 1 s grid.
        assert!(tr.starts_with('_') && tr.ends_with(')'), "{}", tr);
        let cutoff = timerange_start_ns(&format!("[{}", &tr[1..tr.len() - 1]));
        assert_eq!(cutoff % 1_000_000_000, 0, "cutoff {} off the grid", tr);
        // 30 s behind what is being recorded.
        let first = registered
            .iter()
            .find(|(f, _)| *f == keeping_flow)
            .map(|(_, tr)| timerange_start_ns(tr))
            .expect("segments registered");
        let behind = first as i128 - cutoff as i128;
        assert!(
            (27_000_000_000..=33_000_000_000).contains(&behind),
            "cutoff {} is {} ms behind the recording",
            tr,
            behind / 1_000_000
        );
    }
}

/// The harness turns the parking limits off, so a park in these tests never
/// depends on the host disk's free space (a CI runner after a full build is
/// often below the default floor). Parks through the streaming side's path,
/// which goes through the limits like every park.
#[test]
fn tams_parking_in_tests_does_not_depend_on_the_host_disk() {
    use strom::tams::uploader::{park_on_disk, FragmentReady, ParkTarget};
    common::init_static_plugins();
    let flow = format!("harness-{}", uuid::Uuid::new_v4().simple());
    let dir = strom::tams::park::flow_dir(UNREACHABLE_GATEWAY, &flow);
    std::fs::create_dir_all(&dir).unwrap();
    let segment = dir.join("seg_r1_00001.ts");
    std::fs::write(&segment, [0u8; 188]).unwrap();
    let frag = FragmentReady {
        path: segment.clone(),
        start_ns: 1_000_000_000,
        end_ns: 2_000_000_000,
        ts_offset_ns: None,
    };
    let parked = park_on_disk(&frag, &ParkTarget::new(UNREACHABLE_GATEWAY, &flow));
    let sidecar_exists = dir.join("seg_r1_00001.ts.meta").exists();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(parked.is_ok(), "{}", parked.unwrap_err());
    assert!(sidecar_exists);
}

/// OSC PAT/SAT mode mints a SAT and sends it to `gateway_url`. An explicit
/// `osc_service_id` used to skip the host check, so a flow could name any host
/// and collect the instance's SAT (review of #1286).
mod osc_auth {
    use super::*;

    fn build_osc(gateway: &str, service_id: &str) -> Result<(), String> {
        gst::init().unwrap();
        let properties: HashMap<String, PropertyValue> = [
            ("gateway_url", gateway),
            ("auth_mode", "osc"),
            ("osc_service_id", service_id),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), PropertyValue::String(v.into())))
        .collect();
        let ctx = BlockBuildContext::new(vec![], "all".to_string());
        TamsOutputBuilder
            .build("osc_auth_test", &properties, &ctx)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    #[test]
    fn explicit_service_id_does_not_send_a_sat_to_another_host() {
        for gateway in [
            "https://a.eyevinn-tams-gateway.auto.prod.osaas.io@evil.example/",
            "https://evil.example/",
            "http://a.eyevinn-tams-gateway.auto.prod.osaas.io/",
        ] {
            let err = build_osc(gateway, "eyevinn-tams-gateway")
                .expect_err("OSC mode must refuse a gateway outside the service");
            assert!(err.contains("not sending a SAT"), "{gateway}: {err}");
        }
    }
}

/// A flow saved with the released `segment_duration_secs` is migrated on
/// load and written back, so the migration and its log line run once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_segment_duration_is_migrated_and_saved_on_load() {
    use strom_types::block::{BlockInstance, Position};
    use strom_types::Flow;
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut flow = Flow::new("tams-migrate");
    flow.blocks.push(BlockInstance {
        id: "tams".to_string(),
        block_definition_id: "builtin.tams_output".to_string(),
        name: None,
        properties: HashMap::from([("segment_duration_secs".to_string(), PropertyValue::UInt(3))]),
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    let file = dir.path().join("flows.json");
    std::fs::write(
        &file,
        serde_json::json!({ "version": 1, "flows": [flow] }).to_string(),
    )
    .unwrap();
    let state = common::state::in_dir(dir.path(), &std::env::temp_dir());
    state.load_from_storage().await.unwrap();
    let on_disk: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let props = &on_disk["flows"][0]["blocks"][0]["properties"];
    assert!(props.get("segment_duration_secs").is_none(), "{props}");
    assert!(props.get("segment_duration_ms").is_some(), "{props}");
}
