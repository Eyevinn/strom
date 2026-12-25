//! The raw audio a Live Recorder and an RTMP Output encode stays where it was
//! against the picture (#1759). The third such output, over SRT, is in
//! `aac_delay_srt_output_test`.
//!
//! A beep 1 s in goes into the real block as raw 48 kHz audio, beside H.264
//! with B-frames whose first frame is at time 0. What the block writes is
//! demuxed and decoded as a player does it. Without the block's pad offset the
//! beep comes out late by the `avenc_aac` delay, 1024 samples (21.3 ms).

use crate::audioenc_delay_test::{
    add_beep_source, assert_in_sync, beep_after_first_frame_ns, push_beep, FRAMES,
};
use crate::common;
use crate::recorder;
use crate::tams_output_offline_test::x264_with_bframes;

use std::collections::HashMap;
use std::io::Write;
use std::time::{Duration, Instant};
use strom::blocks::builtin::live_recorder::LiveRecorderBuilder;
use strom::blocks::builtin::rtmp::RtmpOutputBuilder;
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;

/// Elements both outputs need beyond core GStreamer.
const REQUIRED: &[&str] = &[
    "appsrc",
    "appsink",
    "videotestsrc",
    "x264enc",
    "h264parse",
    "audioconvert",
    "audioresample",
    "avenc_aac",
    "avdec_aac",
    "aacparse",
    "filesrc",
];

/// `FRAMES` frames of 160x90 I420 at 25 fps, encoded with B-frames, added to
/// `pipeline`. Returns the encoder.
fn bframe_video(pipeline: &gst::Pipeline) -> gst::Element {
    let video = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", FRAMES)
        .build()
        .unwrap();
    let caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                // 8-bit 4:2:0: the RTMP Output refuses the 4:4:4 profile.
                .field("format", "I420")
                .field("width", 160i32)
                .field("height", 90i32)
                .field("framerate", gst::Fraction::new(25, 1))
                .build(),
        )
        .build()
        .unwrap();
    let encoder = x264_with_bframes();
    pipeline.add_many([&video, &caps, &encoder]).unwrap();
    gst::Element::link_many([&video, &caps, &encoder]).unwrap();
    encoder
}

/// Record the beep and the video with a Live Recorder writing `container`, and
/// check the file is in sync.
fn check_live_recorder(container: &str, demux: &str) {
    common::init_static_plugins();
    let muxers = [
        "isofmp4mux",
        "qtdemux",
        "matroskamux",
        "matroskademux",
        "mpegtsmux",
        "tsdemux",
    ];
    if !common::plugins_available(REQUIRED) || !common::plugins_available(&muxers) {
        return;
    }
    let media = tempfile::tempdir().unwrap();
    let properties: HashMap<String, PropertyValue> = [
        ("container", PropertyValue::String(container.into())),
        ("num_video_tracks", PropertyValue::UInt(1)),
        ("num_audio_tracks", PropertyValue::UInt(1)),
        ("filename_prefix", PropertyValue::String("aac_delay".into())),
        ("output_dir", PropertyValue::String("recordings".into())),
        (
            "_media_path",
            PropertyValue::String(media.path().to_string_lossy().to_string()),
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();

    let ctx = common::block::context();
    let built = LiveRecorderBuilder
        .build("rec", &properties, &ctx)
        .expect("Live Recorder block builds");
    let pipeline = gst::Pipeline::new();
    let elements = common::block::install(&pipeline, &built);

    bframe_video(&pipeline)
        .link(&elements["rec:video_input_0"])
        .unwrap();
    let audio = add_beep_source(&pipeline);
    audio.link(&elements["rec:audio_input_0"]).unwrap();
    common::block::run_setups(&ctx);

    // The `appsrc` takes buffers only once it has started.
    pipeline.set_state(gst::State::Playing).unwrap();
    push_beep(&audio);
    recorder::play_to_eos(&pipeline);

    let files = recorder::recordings(media.path(), "aac_delay");
    assert_eq!(files.len(), 1, "one recording: {files:?}");
    assert_in_sync(
        beep_after_first_frame_ns(&files[0], demux),
        &format!("Live Recorder {container}"),
    );
}

/// The `mp4` case runs on Linux and Windows.
#[test]
fn raw_audio_in_a_live_recorder_mp4_is_not_late_by_the_encoder_delay() {
    if common::skip_known_ci_failure(
        &["macos"],
        "the live recorder suite fails on the macOS runner (isofmp4mux with FFmpeg 9.1 AAC), #1334",
    ) {
        return;
    }
    check_live_recorder("mp4", "qtdemux");
}

#[test]
fn raw_audio_in_a_live_recorder_mkv_is_not_late_by_the_encoder_delay() {
    common::init_static_plugins();
    if gst::version() < (1, 26, 0, 0) {
        common::skip_notice("SKIP: the Live Recorder refuses mkv below GStreamer 1.26");
        return;
    }
    check_live_recorder("mkv", "matroskademux");
}

#[test]
fn raw_audio_in_a_live_recorder_mpegts_is_not_late_by_the_encoder_delay() {
    check_live_recorder("mpegts", "tsdemux");
}

/// The audio and video tags in `flv`: how many, their payload bytes, and their
/// timestamps in milliseconds. Tells a muxer that left audio out from a reader
/// that lost it. Each audio tag is also listed as `ms:size:head`, `head` being
/// its first two bytes (for AAC the format flags and the packet type, 0 for a
/// sequence header), with `!` if the size written after it is wrong.
fn flv_tags(flv: &[u8]) -> String {
    let mut audio = Vec::new();
    let mut video = Vec::new();
    let mut each = Vec::new();
    let mut bytes = [0usize; 2];
    // The file header (9 bytes) and the first previous-tag size (4).
    let mut at = 13;
    while let Some(header) = flv.get(at..at + 11) {
        let size = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        let ms = u32::from_be_bytes([header[7], header[4], header[5], header[6]]);
        match header[0] {
            8 => {
                audio.push(ms);
                bytes[0] += size;
                let head = flv.get(at + 11..at + 11 + size.min(2)).unwrap_or(&[]);
                let trailer = flv.get(at + 11 + size..at + 15 + size);
                let right = trailer == Some(&(11 + size as u32).to_be_bytes()[..]);
                each.push(format!(
                    "{ms}:{size}:{head:02x?}{}",
                    if right { "" } else { "!" }
                ));
            }
            9 => {
                video.push(ms);
                bytes[1] += size;
            }
            _ => {}
        }
        // Header, payload and the previous-tag size after it.
        at += 11 + size + 4;
    }
    format!(
        "{} audio tags, {} bytes, first {:?}, last {:?}; {} video tags, {} bytes, \
         first {:?}, last {:?}; audio tags: {}",
        audio.len(),
        bytes[0],
        &audio[..audio.len().min(4)],
        audio.last(),
        video.len(),
        bytes[1],
        &video[..video.len().min(4)],
        video.last(),
        each.join(" ")
    )
}

/// What `flvmux` writes in the RTMP Output, with an `appsink` in place of
/// `rtmp2sink` (see `rtmp_output_test` for why the real sink stays out).
#[test]
fn raw_audio_in_an_rtmp_output_is_not_late_by_the_encoder_delay() {
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED)
        || !common::plugins_available(&["rtmp2sink", "flvmux", "flvdemux"])
    {
        return;
    }
    let properties = HashMap::from([
        (
            "location".to_string(),
            PropertyValue::String("rtmp://127.0.0.1:9/live/nothing".to_string()),
        ),
        ("sync".to_string(), PropertyValue::Bool(false)),
    ]);
    let ctx = common::block::context();
    let built = RtmpOutputBuilder
        .build("rtmp0", &properties, &ctx)
        .expect("RTMP Output block builds");
    let pipeline = gst::Pipeline::new();
    let elements = common::block::install_except(&pipeline, &built, &["rtmp0:rtmp_sink"]);
    let sink = gst::ElementFactory::make("appsink")
        .property("sync", false)
        .property("async", false)
        .build()
        .unwrap();
    pipeline.add(&sink).unwrap();
    elements["rtmp0:rtmp_flvmux"].link(&sink).unwrap();
    let sink = sink.downcast::<gstreamer_app::AppSink>().unwrap();

    bframe_video(&pipeline)
        .link(&elements["rtmp0:rtmp_video_input"])
        .unwrap();
    let audio = add_beep_source(&pipeline);
    audio.link(&elements["rtmp0:rtmp_audio_input"]).unwrap();
    common::block::run_setups(&ctx);

    pipeline.set_state(gst::State::Playing).unwrap();
    push_beep(&audio);

    let bus = pipeline.bus().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut flv = Vec::new();
    while !sink.is_eos() {
        assert!(Instant::now() < deadline, "no end of stream from flvmux");
        if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            panic!("the RTMP Output pipeline failed: {msg:?}");
        }
        if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
            let buffer = sample.buffer().expect("a buffer");
            flv.extend_from_slice(&buffer.map_readable().expect("readable"));
        }
    }
    if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
        panic!("the RTMP Output pipeline failed: {msg:?}");
    }
    pipeline.set_state(gst::State::Null).unwrap();
    let _ = writeln!(std::io::stderr(), "RTMP Output FLV: {}", flv_tags(&flv));

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("output.flv");
    std::fs::write(&file, &flv).unwrap();
    assert_in_sync(beep_after_first_frame_ns(&file, "flvdemux"), "RTMP Output");
}
