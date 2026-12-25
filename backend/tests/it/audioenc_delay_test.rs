//! The Audio Encoder block's AAC output keeps sound where it was (#1701).
//!
//! A beep at a known time goes through the block and is decoded as a player
//! decodes it, priming samples included. Without compensation it comes out
//! late by the encoder delay (33 ms with `voaacenc`).
//!
//! It is measured at the block's output, and against the picture (H.264 with
//! B-frames, first frame at time 0) in what TAMS Output stores and in the MP4
//! the Recorder writes, as an offline export does. The export test feeds the
//! encoders from test sources: the Media Player that reads the store is not in
//! it.

use crate::common;
use crate::recorder;
use crate::tams_output_offline_test::{
    assert_complete, events_until_finished, runtime, start_gateway, x264_with_bframes, OfflineWrite,
};

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::audioenc::AudioEncBuilder;
use strom::blocks::BlockBuilder;
use strom_types::PropertyValue;

const RATE: u64 = 48_000;
/// Where the beep starts: 1 s in.
const BEEP_AT: u64 = RATE;
const BEEP_LEN: u64 = RATE / 10;
const CHUNK: u64 = 1024;
const TOLERANCE_NS: i64 = 10_000_000;
/// The video beside the beep: 2 s at 25 fps, as long as the audio.
pub(crate) const FRAMES: i32 = 50;

fn samples_ns(samples: u64) -> u64 {
    samples * 1_000_000_000 / RATE
}

/// Two seconds of stereo S16LE silence with a 1 kHz beep, in `CHUNK` buffers.
pub(crate) fn push_beep(src: &gstreamer_app::AppSrc) {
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

/// Whether an AAC encoder the block picks by default is there. CI has
/// `voaacenc`.
fn aac_encoder_available() -> bool {
    let has_encoder = ["fdkaacenc", "voaacenc"]
        .iter()
        .any(|e| gst::ElementFactory::find(e).is_some());
    has_encoder || common::plugins_available(&["voaacenc"])
}

/// An Audio Encoder block in `pipeline`, fed by an `appsrc` for [`push_beep`].
/// Returns the `appsrc` and the block's output element.
fn add_beep_encoder(
    pipeline: &gst::Pipeline,
    instance_id: &str,
) -> (gstreamer_app::AppSrc, gst::Element) {
    let built = AudioEncBuilder
        .build(instance_id, &HashMap::new(), &common::block::context())
        .expect("Audio Encoder block builds");
    let elements = common::block::install(pipeline, &built);
    let src = add_beep_source(pipeline);
    src.link(&elements[&format!("{instance_id}:audioconvert")])
        .unwrap();
    (src, elements[&format!("{instance_id}:capsfilter")].clone())
}

/// A stereo 48 kHz `appsrc` in `pipeline`, for [`push_beep`].
pub(crate) fn add_beep_source(pipeline: &gst::Pipeline) -> gstreamer_app::AppSrc {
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
    pipeline.add(&src).unwrap();
    src.downcast::<gstreamer_app::AppSrc>().unwrap()
}

/// The running time of `sample`'s buffer, negative before the segment starts.
fn frame_running_ns(sample: &gst::Sample) -> i64 {
    let segment = sample
        .segment()
        .and_then(|s| s.downcast_ref::<gst::ClockTime>())
        .expect("a time segment");
    let ns = |t: Option<gst::ClockTime>| t.map_or(0, |t| t.nseconds() as i64);
    let pts = sample.buffer().and_then(|b| b.pts()).expect("a PTS");
    pts.nseconds() as i64 - ns(segment.start()) - ns(segment.offset()) + ns(segment.base())
}

/// What the decoder gave, for the failure that finds no beep in it.
#[derive(Default)]
struct Decoded {
    buffers: usize,
    frames: usize,
    first_pts: Option<gst::ClockTime>,
    last_pts: Option<gst::ClockTime>,
    segment_start: Option<gst::ClockTime>,
    peak: u16,
}

impl Decoded {
    /// Count in a buffer of stereo S16LE.
    fn add(&mut self, sample: &gst::Sample) {
        let Some(buffer) = sample.buffer() else {
            return;
        };
        self.buffers += 1;
        self.first_pts = self.first_pts.or(buffer.pts());
        self.last_pts = buffer.pts();
        self.segment_start = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .and_then(|s| s.start());
        if let Ok(map) = buffer.map_readable() {
            let (values, _) = map.as_slice().as_chunks::<2>();
            self.frames += values.len() / 2;
            for value in values {
                self.peak = self.peak.max(i16::from_le_bytes(*value).unsigned_abs());
            }
        }
    }

    fn report(&self) -> String {
        let Self {
            buffers,
            frames,
            first_pts,
            last_pts,
            segment_start,
            peak,
        } = self;
        format!(
            "{buffers} buffers, {frames} frames, first PTS {first_pts:?}, \
             last PTS {last_pts:?}, segment start {segment_start:?}, peak level {peak}"
        )
    }
}

/// What passed one pad of the read-back, for the failure that finds no beep.
#[derive(Default)]
struct Passed {
    buffers: usize,
    bytes: usize,
    last_pts: Option<gst::ClockTime>,
    /// Caps, segments, gaps and EOS, each after how many buffers it came.
    events: Vec<String>,
}

impl Passed {
    fn report(&self) -> String {
        let Self {
            buffers,
            bytes,
            last_pts,
            events,
        } = self;
        format!("{buffers} buffers, {bytes} bytes, last PTS {last_pts:?}, events {events:?}")
    }
}

/// Count what passes `pad` of the element named `element`. The probe is a
/// diagnostic: it places lost audio before or after an element.
fn watch(pipeline: &gst::Pipeline, element: &str, pad: &str) -> Arc<Mutex<Passed>> {
    let passed = Arc::new(Mutex::new(Passed::default()));
    let seen = Arc::clone(&passed);
    pipeline
        .by_name(element)
        .unwrap()
        .static_pad(pad)
        .unwrap()
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                let passed: &mut Passed = &mut seen.lock().unwrap();
                match info.data.as_ref() {
                    Some(gst::PadProbeData::Buffer(buffer)) => {
                        passed.buffers += 1;
                        passed.bytes += buffer.size();
                        passed.last_pts = buffer.pts();
                    }
                    Some(gst::PadProbeData::Event(event)) => {
                        let what = match event.view() {
                            gst::EventView::Caps(c) => format!("caps {}", c.caps()),
                            gst::EventView::Segment(s) => format!("segment {:?}", s.segment()),
                            gst::EventView::Gap(g) => format!("gap {:?}", g.get()),
                            gst::EventView::Eos(_) => "eos".to_string(),
                            _ => return gst::PadProbeReturn::Ok,
                        };
                        let at = passed.buffers;
                        passed.events.push(format!("after {at}: {what}"));
                    }
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            },
        );
    passed
}

/// Demux the file at `path` with `demux`, decode its audio as a player does,
/// and return how long after the first video frame the beep starts.
pub(crate) fn beep_after_first_frame_ns(path: &Path, demux: &str) -> i64 {
    let pipeline = gst::parse::launch(&format!(
        "filesrc name=src ! {demux} name=d \
         d. ! video/x-h264 ! queue ! h264parse ! appsink name=v sync=false \
         d. ! audio/mpeg ! queue ! aacparse name=parse ! avdec_aac ! audioconvert \
         ! audio/x-raw,format=S16LE,layout=interleaved,channels=2 ! appsink name=a sync=false"
    ))
    .unwrap()
    .downcast::<gst::Pipeline>()
    .unwrap();
    // `location` as a property, not in the launch string (#1434).
    pipeline
        .by_name("src")
        .unwrap()
        .set_property("location", path.to_str().unwrap());
    let appsink = |name: &str| {
        pipeline
            .by_name(name)
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap()
    };
    let (video, audio) = (appsink("v"), appsink("a"));
    // What the demuxer handed on, and what the decoder was then given.
    let demuxed = watch(&pipeline, "parse", "sink");
    let parsed = watch(&pipeline, "parse", "src");
    let mut warnings = Vec::new();
    pipeline.set_state(gst::State::Playing).unwrap();

    let bus = pipeline.bus().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut frames = Vec::new();
    let mut onset = None;
    let mut decoded = Decoded::default();
    while !(video.is_eos() && audio.is_eos()) {
        assert!(Instant::now() < deadline, "no end of stream from {demux}");
        // Popping drops what does not match, so warnings are taken here too.
        while let Some(msg) =
            bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Warning])
        {
            match msg.view() {
                gst::MessageView::Warning(w) => {
                    warnings.push(format!("{} ({:?})", w.error(), w.debug()))
                }
                _ => panic!("cannot read back through {demux}: {msg:?}"),
            }
        }
        if let Some(sample) = video.try_pull_sample(gst::ClockTime::from_mseconds(10)) {
            frames.push(frame_running_ns(&sample));
        }
        if let Some(sample) = audio.try_pull_sample(gst::ClockTime::from_mseconds(10)) {
            decoded.add(&sample);
            onset = onset.or_else(|| onset_ns(&sample));
        }
    }
    // A warning posted just before the end of stream is still on the bus.
    while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Warning]) {
        if let gst::MessageView::Warning(w) = msg.view() {
            warnings.push(format!("{} ({:?})", w.error(), w.debug()));
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();

    assert_eq!(frames.len(), FRAMES as usize, "video frames read back");
    let first_frame = frames.into_iter().min().unwrap();
    let Some(onset) = onset else {
        let report = format!(
            "no beep in the audio decoded through {demux}: {}\n\
             into aacparse: {}\nout of aacparse: {}\nwarnings: {warnings:?}",
            decoded.report(),
            demuxed.lock().unwrap().report(),
            parsed.lock().unwrap().report(),
        );
        let _ = writeln!(std::io::stderr(), "{report}");
        panic!("{report}");
    };
    onset as i64 - first_frame
}

/// The beep starts [`BEEP_AT`] after the first frame in what was fed in.
pub(crate) fn assert_in_sync(beep_after_first_frame: i64, what: &str) {
    let late_ns = beep_after_first_frame - samples_ns(BEEP_AT) as i64;
    assert!(
        late_ns.abs() <= TOLERANCE_NS,
        "{what}: the beep is {:.1} ms late against the picture",
        late_ns as f64 / 1e6
    );
}

#[test]
fn aac_from_the_audio_encoder_block_is_not_late_by_the_encoder_delay() {
    common::init_static_plugins();
    if !common::plugins_available(&["appsrc", "appsink", "aacparse", "avdec_aac"])
        || !aac_encoder_available()
    {
        return;
    }

    let pipeline = gst::Pipeline::new();
    let (src, output) = add_beep_encoder(&pipeline, "aenc_delay");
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
        .add_many([&decoder, &convert, &raw, &sink])
        .unwrap();
    gst::Element::link_many([&output, &decoder, &convert, &raw, &sink]).unwrap();

    pipeline.set_state(gst::State::Playing).unwrap();
    push_beep(&src);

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

/// The import into TAMS (#1701): Audio Encoder block into TAMS Output, offline,
/// beside video with B-frames. In the stored MPEG-TS segment the beep is where
/// it was against the picture.
#[test]
fn beep_stays_with_the_picture_in_the_segment_tams_output_stores() {
    common::init_static_plugins();
    if !common::plugins_available(&[
        "appsrc",
        "appsink",
        "aacparse",
        "avdec_aac",
        "videotestsrc",
        "x264enc",
        "h264parse",
        "mpegtsmux",
        "tsdemux",
        "filesrc",
    ]) || !aac_encoder_available()
    {
        return;
    }
    let runtime = runtime();
    let (gateway, _registered, segments, _recorded) = start_gateway(&runtime, Duration::ZERO);
    // 10 s segments on a start that is a multiple of 10 s: the 2 s file is one.
    let write = OfflineWrite::new_with_audio_input(&gateway, 10_000, FRAMES, "1700000000:0");
    let (src, output) = add_beep_encoder(&write.pipeline, "aenc_tams");
    let input = write
        .pipeline
        .by_name(&format!("{}:audio_input_0", write.instance_id))
        .expect("the TAMS Output audio input");
    output.link(&input).unwrap();

    let mut rx = write.events.subscribe();
    write.start(&runtime);
    push_beep(&src);
    assert!(
        write.wait_for_eos(Duration::from_secs(60)).is_some(),
        "the pipeline never reached EOS"
    );
    let events = events_until_finished(&mut rx, 1, Duration::from_secs(30));
    assert_complete(&events, &write.parked());
    write.stop();

    let segments = segments.lock().unwrap().clone();
    assert_eq!(segments.len(), 1, "one stored segment");
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("segment.ts");
    std::fs::write(&file, &segments[0].1).unwrap();
    assert_in_sync(
        beep_after_first_frame_ns(&file, "tsdemux"),
        "stored TAMS segment",
    );
    runtime.shutdown_background();
}

/// The offline export (#1701): Audio Encoder block into the Recorder's compact
/// MP4, beside video with B-frames. In the file the beep is where it was
/// against the picture.
#[test]
fn beep_stays_with_the_picture_in_the_mp4_the_recorder_writes() {
    common::init_static_plugins();
    if !recorder::plugins_available()
        || !common::plugins_available(&["appsink", "qtdemux", "avdec_aac"])
        || !aac_encoder_available()
    {
        return;
    }
    let media = tempfile::tempdir().unwrap();
    let pipeline = gst::Pipeline::new();
    let rec = recorder::add_recorder(
        &pipeline,
        "av_export",
        media.path(),
        &[
            ("container", PropertyValue::String("mp4".into())),
            ("compact_mp4", PropertyValue::Bool(true)),
            ("num_video_tracks", PropertyValue::UInt(1)),
            ("num_audio_tracks", PropertyValue::UInt(1)),
        ],
    );

    let video = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", FRAMES)
        .build()
        .unwrap();
    let video_caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("width", 160)
                .field("height", 90)
                .field("framerate", gst::Fraction::new(25, 1))
                .build(),
        )
        .build()
        .unwrap();
    let encoder = x264_with_bframes();
    pipeline.add_many([&video, &video_caps, &encoder]).unwrap();
    gst::Element::link_many([&video, &video_caps, &encoder]).unwrap();
    encoder.link(&rec.input("video_input_0")).unwrap();

    let (src, output) = add_beep_encoder(&pipeline, "aenc_export");
    output.link(&rec.input("audio_input_0")).unwrap();
    rec.run_setups();

    // The `appsrc` takes buffers only once it has started.
    pipeline.set_state(gst::State::Playing).unwrap();
    push_beep(&src);
    recorder::play_to_eos(&pipeline);

    let files = recorder::recordings(media.path(), "av_export");
    assert_eq!(files.len(), 1, "one recording: {files:?}");
    assert_in_sync(
        beep_after_first_frame_ns(&files[0], "qtdemux"),
        "recorded MP4",
    );
}
