//! The raw audio an MPEG-TS/SRT Output encodes stays where it was against the
//! picture (#1759).
//!
//! A beep 1 s in goes into the real block as raw 48 kHz audio, beside H.264
//! with B-frames whose first frame is at time 0. The muxed bytes are taken as
//! they leave `mpegtsmux` for `srtsink`, then demuxed and decoded as a player
//! does it. Without the block's pad offset the beep comes out late by the
//! `avenc_aac` delay, 1024 samples (21.3 ms).

use crate::audioenc_delay_test::{
    add_beep_source, assert_in_sync, beep_after_first_frame_ns, push_beep, FRAMES,
};
use crate::common;
use crate::tams_output_offline_test::x264_with_bframes;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::mpegtssrt::MpegTsSrtOutputBuilder;
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;

const REQUIRED: &[&str] = &[
    "mpegtsmux",
    "tsdemux",
    "srtsink",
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

#[test]
#[serial_test::serial(srt)]
fn raw_audio_in_an_mpegts_srt_output_is_not_late_by_the_encoder_delay() {
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    // A listener nothing connects to: the test reads the muxer's output.
    let properties = HashMap::from([
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(1)),
        (
            "srt_uri".to_string(),
            PropertyValue::String(format!(
                "srt://127.0.0.1:{}?mode=listener",
                common::listener_port()
            )),
        ),
        (
            "wait_for_connection".to_string(),
            PropertyValue::Bool(false),
        ),
    ]);
    let ctx = common::block::context();
    let built = MpegTsSrtOutputBuilder
        .build("tsout", &properties, &ctx)
        .expect("MPEG-TS/SRT Output block builds");
    let pipeline = gst::Pipeline::new();
    let elements = common::block::install(&pipeline, &built);
    let mux = elements["tsout:mpegtsmux"].clone();

    let video = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", FRAMES)
        .build()
        .unwrap();
    let video_caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", "I420")
                .field("width", 160i32)
                .field("height", 90i32)
                .field("framerate", gst::Fraction::new(25, 1))
                .build(),
        )
        .build()
        .unwrap();
    let encoder = x264_with_bframes();
    pipeline.add_many([&video, &video_caps, &encoder]).unwrap();
    gst::Element::link_many([&video, &video_caps, &encoder]).unwrap();
    encoder.link(&elements["tsout:video_input"]).unwrap();

    let audio = add_beep_source(&pipeline);
    audio.link(&elements["tsout:audio_input_0"]).unwrap();
    common::block::run_setups(&ctx);

    // The block requests a muxer pad when a track's caps arrive. Buffers are
    // held until both tracks have one, so neither is muxed alone; caps events
    // pass a BUFFER block.
    let held: Vec<(gst::Pad, gst::PadProbeId)> = [encoder, audio.clone().upcast::<gst::Element>()]
        .iter()
        .map(|source| {
            let pad = source.static_pad("src").unwrap();
            let id = pad
                .add_probe(
                    gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
                    |_, _| gst::PadProbeReturn::Ok,
                )
                .expect("block probe attaches");
            (pad, id)
        })
        .collect();

    // Test tap on the muxer output, never in the block. mpegtsmux pushes buffer
    // lists, so the probe takes both.
    let bytes: Arc<Mutex<Vec<u8>>> = Arc::default();
    let tap = Arc::clone(&bytes);
    mux.static_pad("src")
        .unwrap()
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, info| {
                let append = |b: &gst::BufferRef| {
                    if let Ok(map) = b.map_readable() {
                        tap.lock().unwrap().extend_from_slice(map.as_slice());
                    }
                };
                match info.data {
                    Some(gst::PadProbeData::Buffer(ref b)) => append(b),
                    Some(gst::PadProbeData::BufferList(ref l)) => l.iter().for_each(append),
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            },
        )
        .expect("tap attaches");

    pipeline.set_state(gst::State::Playing).unwrap();
    push_beep(&audio);

    let bus = pipeline.bus().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut held = Some(held);
    loop {
        assert!(Instant::now() < deadline, "no end of stream");
        if mux.sink_pads().len() == 2 {
            for (pad, id) in held.take().into_iter().flatten() {
                pad.remove_probe(id);
            }
        }
        if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(20)) {
            match msg.view() {
                gst::MessageView::Error(err) => {
                    panic!("pipeline error: {} ({:?})", err.error(), err.debug())
                }
                gst::MessageView::Eos(_) => break,
                _ => {}
            }
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("output.ts");
    std::fs::write(&file, &*bytes.lock().unwrap()).unwrap();
    assert_in_sync(
        beep_after_first_frame_ns(&file, "tsdemux"),
        "MPEG-TS/SRT Output",
    );
}
