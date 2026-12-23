//! The Audio Encoder block's AAC output keeps sound where it was (#1701).
//!
//! A beep at a known time goes through the block and is decoded as a player
//! decodes it, priming samples included. Without compensation it comes out
//! late by the encoder delay (33 ms with `voaacenc`).

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use strom::blocks::builtin::audioenc::AudioEncBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};

const RATE: u64 = 48_000;
/// Where the beep starts: 1 s in.
const BEEP_AT: u64 = RATE;
const BEEP_LEN: u64 = RATE / 10;
const CHUNK: u64 = 1024;
const TOLERANCE_NS: i64 = 10_000_000;

fn samples_ns(samples: u64) -> u64 {
    samples * 1_000_000_000 / RATE
}

/// Two seconds of stereo S16LE silence with a 1 kHz beep, in `CHUNK` buffers.
fn push_beep(src: &gstreamer_app::AppSrc) {
    let total = 2 * RATE;
    let mut at = 0;
    while at < total {
        let len = CHUNK.min(total - at);
        let mut data = Vec::with_capacity(len as usize * 4);
        for n in at..at + len {
            let value = if (BEEP_AT..BEEP_AT + BEEP_LEN).contains(&n) {
                let phase = (n - BEEP_AT) as f64 * 1_000.0 / RATE as f64;
                // Cosine: full level from the first sample.
                ((phase * std::f64::consts::TAU).cos() * 26_000.0) as i16
            } else {
                0
            };
            data.extend_from_slice(&value.to_le_bytes());
            data.extend_from_slice(&value.to_le_bytes());
        }
        let mut buffer = gst::Buffer::from_mut_slice(data);
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(gst::ClockTime::from_nseconds(samples_ns(at)));
            buffer.set_duration(gst::ClockTime::from_nseconds(samples_ns(len)));
        }
        src.push_buffer(buffer).expect("appsrc takes the buffer");
        at += len;
    }
    src.end_of_stream().expect("appsrc takes EOS");
}

/// Running time of the first loud decoded sample, if `sample` has one.
fn onset_ns(sample: &gst::Sample) -> Option<u64> {
    let buffer = sample.buffer()?;
    let map = buffer.map_readable().ok()?;
    let (frames, _) = map.as_slice().as_chunks::<4>();
    let first = frames
        .iter()
        .position(|f| i16::from_le_bytes([f[0], f[1]]).unsigned_abs() > 8_000)?;
    let segment = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
    let start = segment.to_running_time(buffer.pts()?)?;
    Some(start.nseconds() + samples_ns(first as u64))
}

#[test]
fn aac_from_the_audio_encoder_block_is_not_late_by_the_encoder_delay() {
    common::init_static_plugins();
    if !common::plugins_available(&["appsrc", "appsink", "aacparse", "avdec_aac"]) {
        return;
    }
    // The encoders the block picks by default. CI has `voaacenc`.
    let has_encoder = ["fdkaacenc", "voaacenc"]
        .iter()
        .any(|e| gst::ElementFactory::find(e).is_some());
    if !has_encoder && !common::plugins_available(&["voaacenc"]) {
        return;
    }

    let pipeline = gst::Pipeline::new();
    let instance_id = "aenc_delay";
    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let built = AudioEncBuilder
        .build(instance_id, &HashMap::new(), &ctx)
        .expect("Audio Encoder block builds");
    for (_, element) in &built.elements {
        pipeline.add(element).unwrap();
    }
    for (from, to) in &built.internal_links {
        let src = pipeline.by_name(&from.element_id).unwrap();
        let dst = pipeline.by_name(&to.element_id).unwrap();
        src.link_pads(from.pad_name.as_deref(), &dst, to.pad_name.as_deref())
            .expect("internal Audio Encoder link");
    }

    let src = gst::ElementFactory::make("appsrc")
        .property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("format", "S16LE")
                .field("layout", "interleaved")
                .field("rate", RATE as i32)
                .field("channels", 2i32)
                .field("channel-mask", gst::Bitmask::new(0x3))
                .build(),
        )
        .property_from_str("format", "time")
        .build()
        .unwrap();
    let decoder = gst::ElementFactory::make("avdec_aac").build().unwrap();
    let convert = gst::ElementFactory::make("audioconvert").build().unwrap();
    let raw = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("format", "S16LE")
                .field("layout", "interleaved")
                .field("channels", 2i32)
                .build(),
        )
        .build()
        .unwrap();
    let sink = gst::ElementFactory::make("appsink")
        .property("sync", false)
        .build()
        .unwrap();
    pipeline
        .add_many([&src, &decoder, &convert, &raw, &sink])
        .unwrap();
    let input = pipeline
        .by_name(&format!("{instance_id}:audioconvert"))
        .unwrap();
    let output = pipeline
        .by_name(&format!("{instance_id}:capsfilter"))
        .unwrap();
    src.link(&input).unwrap();
    gst::Element::link_many([&output, &decoder, &convert, &raw, &sink]).unwrap();

    pipeline.set_state(gst::State::Playing).unwrap();
    push_beep(&src.downcast::<gstreamer_app::AppSrc>().unwrap());

    let sink = sink.downcast::<gstreamer_app::AppSink>().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut onset = None;
    while !sink.is_eos() {
        assert!(
            Instant::now() < deadline,
            "no end of stream from the decoded audio"
        );
        if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
            onset = onset.or_else(|| onset_ns(&sample));
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();

    let onset = onset.expect("the beep is in the decoded audio");
    let late_ns = onset as i64 - samples_ns(BEEP_AT) as i64;
    assert!(
        late_ns.abs() <= TOLERANCE_NS,
        "the beep is {:.1} ms late after AAC encode and decode",
        late_ns as f64 / 1e6
    );
}
