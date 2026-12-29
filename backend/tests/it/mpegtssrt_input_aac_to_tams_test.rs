//! Can the AAC an MPEG-TS/SRT Input received be recorded by TAMS Output as it
//! is, beside a picture that is encoded again (#1877)?
//!
//! One SRT caller sends H.264 with B-frames and two AAC tracks at 48 kHz, with
//! a white frame and a beep on each whole second. The real block
//! (`decode=false`, so its audio outputs are what arrived, retimed from
//! arrival) feeds two TAMS Outputs in one pipeline. Both get the same picture,
//! decoded and encoded again. One gets the AAC as it arrived, the other gets it
//! decoded and encoded again by the Audio Encoder block. Each stored segment is
//! demuxed and decoded as a player does it, and the beep is measured against
//! the white frame.
//!
//! This answers a question about what the blocks already do. It guards no fix.

use crate::audioenc_delay_test::{aac_encoder_available, frame_running_ns};
use crate::common;
use crate::tams_output_offline_test::{runtime, start_gateway, x264_with_bframes};
use crate::tams_output_test::ts_timeline::pes_per_pid;

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::io::Write;
use std::time::{Duration, Instant};
use strom::blocks::builtin::audioenc::AudioEncBuilder;
use strom::blocks::builtin::mpegtssrt_input::MpegTsSrtInputBuilder;
use strom::blocks::builtin::tams_output::TamsOutputBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom_types::PropertyValue;

pub(crate) const REQUIRED: &[&str] = &[
    "srtsrc",
    "srtsink",
    "tsdemux",
    "mpegtsmux",
    "appsrc",
    "appsink",
    "filesrc",
    "tee",
    "queue",
    "x264enc",
    "h264parse",
    "avdec_h264",
    "videoconvert",
    "audioconvert",
    "aacparse",
    "avenc_aac",
    "avdec_aac",
];

pub(crate) const RATE: u64 = 48_000;
pub(crate) const FPS: u64 = 25;
const WIDTH: usize = 160;
const HEIGHT: usize = 90;
/// How long the caller sends. With 2 s segments, several whole ones.
pub(crate) const SECONDS: u64 = 12;
/// Video and the two audio tracks, on the PIDs TAMS Output gives them.
pub(crate) const PIDS: [u16; 3] = [0x41, 0x42, 0x43];
/// The caller's own `avenc_aac` delay, 1024 samples, which it cancels, so that
/// what it sends is in sync.
const SOURCE_AAC_DELAY_NS: i64 = 1024 * 1_000_000_000 / RATE as i64;
/// How much further from the picture the original AAC may be than the AAC
/// encoded again: the accuracy of finding where a decoded beep starts.
pub(crate) const TOLERANCE_NS: i64 = 5_000_000;

fn appsrc(caps: gst::Caps) -> gstreamer_app::AppSrc {
    gst::ElementFactory::make("appsrc")
        .property("caps", caps)
        .property("is-live", true)
        .property_from_str("format", "time")
        .build()
        .unwrap()
        .downcast()
        .unwrap()
}

/// The SRT caller: its pipeline, video source and two audio sources.
pub(crate) struct Caller {
    pub(crate) pipeline: gst::Pipeline,
    video: gstreamer_app::AppSrc,
    audio: [gstreamer_app::AppSrc; 2],
}

pub(crate) fn caller(port: u16) -> Caller {
    caller_with_audio(port, "avenc_aac", "aacparse", SOURCE_AAC_DELAY_NS)
}

/// [`caller`] with its audio encoded by `audio_encoder`, whose delay is
/// `delay_ns`, and framed by `audio_parser`.
pub(crate) fn caller_with_audio(
    port: u16,
    audio_encoder: &str,
    audio_parser: &str,
    delay_ns: i64,
) -> Caller {
    let pipeline = gst::Pipeline::new();
    let mux = gst::ElementFactory::make("mpegtsmux")
        .property("alignment", 7i32)
        .build()
        .unwrap();
    let sink = gst::ElementFactory::make("srtsink")
        .property(
            "uri",
            format!("srt://127.0.0.1:{port}?mode=caller&latency=20"),
        )
        .property("wait-for-connection", true)
        .property("sync", false)
        .build()
        .unwrap();
    pipeline.add_many([&mux, &sink]).unwrap();
    mux.link(&sink).unwrap();

    let video = appsrc(
        gst::Caps::builder("video/x-raw")
            .field("format", "I420")
            .field("width", WIDTH as i32)
            .field("height", HEIGHT as i32)
            .field("framerate", gst::Fraction::new(FPS as i32, 1))
            .build(),
    );
    let encoder = x264_with_bframes();
    let parse = gst::ElementFactory::make("h264parse").build().unwrap();
    pipeline
        .add_many([video.upcast_ref(), &encoder, &parse])
        .unwrap();
    gst::Element::link_many([video.upcast_ref(), &encoder, &parse]).unwrap();
    parse.link_pads(Some("src"), &mux, Some("sink_65")).unwrap();

    let audio = ["sink_66", "sink_67"].map(|mux_pad| {
        let src = appsrc(
            gst::Caps::builder("audio/x-raw")
                .field("format", "S16LE")
                .field("layout", "interleaved")
                .field("rate", RATE as i32)
                .field("channels", 2i32)
                .field("channel-mask", gst::Bitmask::new(0x3))
                .build(),
        );
        let convert = gst::ElementFactory::make("audioconvert").build().unwrap();
        let encoder = gst::ElementFactory::make(audio_encoder).build().unwrap();
        let parse = gst::ElementFactory::make(audio_parser).build().unwrap();
        pipeline
            .add_many([src.upcast_ref(), &convert, &encoder, &parse])
            .unwrap();
        gst::Element::link_many([src.upcast_ref(), &convert, &encoder, &parse]).unwrap();
        parse
            .static_pad("src")
            .unwrap()
            .set_offset(-delay_ns);
        parse.link_pads(Some("src"), &mux, Some(mux_pad)).unwrap();
        src
    });

    Caller {
        pipeline,
        video,
        audio,
    }
}

impl Caller {
    /// Push video frame `n`: white on each whole second but the first, else
    /// black.
    pub(crate) fn push_frame(&self, n: u64) {
        let white = n > 0 && n.is_multiple_of(FPS);
        let luma = if white { 235u8 } else { 16 };
        let mut data = vec![128u8; WIDTH * HEIGHT * 3 / 2];
        data[..WIDTH * HEIGHT].fill(luma);
        push(
            &self.video,
            data,
            n * 1_000_000_000 / FPS,
            1_000_000_000 / FPS,
        );
    }

    /// Push 1024 samples of both tracks from sample `at`: a 100 ms beep from
    /// each whole second but the first, else silence.
    pub(crate) fn push_audio(&self, at: u64) {
        for (src, freq) in self.audio.iter().zip([1_000.0, 2_000.0]) {
            let mut data = Vec::with_capacity(1024 * 4);
            for n in at..at + 1024 {
                let value = if n >= RATE && n % RATE < RATE / 10 {
                    let phase = (n % RATE) as f64 * freq / RATE as f64;
                    // Cosine: full level from the first sample.
                    ((phase * std::f64::consts::TAU).cos() * 26_000.0) as i16
                } else {
                    0
                };
                data.extend_from_slice(&value.to_le_bytes());
                data.extend_from_slice(&value.to_le_bytes());
            }
            push(
                src,
                data,
                at * 1_000_000_000 / RATE,
                1024 * 1_000_000_000 / RATE,
            );
        }
    }
}

fn push(src: &gstreamer_app::AppSrc, data: Vec<u8>, pts_ns: u64, duration_ns: u64) {
    let mut buffer = gst::Buffer::from_mut_slice(data);
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.set_pts(gst::ClockTime::from_nseconds(pts_ns));
        buffer.set_duration(gst::ClockTime::from_nseconds(duration_ns));
    }
    src.push_buffer(buffer).expect("appsrc takes the buffer");
}

/// A TAMS Output with one video and two audio tracks in `pipeline`. Returns its
/// video input and audio inputs.
pub(crate) fn add_tams_output(
    pipeline: &gst::Pipeline,
    ctx: &BlockBuildContext,
    name: &str,
    gateway: &str,
) -> (gst::Element, [gst::Element; 2]) {
    let instance_id = format!("{}_{}", name, uuid::Uuid::new_v4().simple());
    let properties = HashMap::from([
        (
            "gateway_url".to_string(),
            PropertyValue::String(gateway.to_string()),
        ),
        (
            "segment_duration_ms".to_string(),
            PropertyValue::UInt(2_000),
        ),
        (
            "container".to_string(),
            PropertyValue::String("mpegts".to_string()),
        ),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(2)),
    ]);
    let built = TamsOutputBuilder
        .build(&instance_id, &properties, ctx)
        .expect("TAMS Output block builds");
    let elements = common::block::install(pipeline, &built);
    let input = |pad: &str| elements[&format!("{instance_id}:{pad}")].clone();
    (
        input("video_input_0"),
        [input("audio_input_0"), input("audio_input_1")],
    )
}

pub(crate) fn queue(pipeline: &gst::Pipeline) -> gst::Element {
    let queue = gst::ElementFactory::make("queue").build().unwrap();
    pipeline.add(&queue).unwrap();
    queue
}

/// A `tee` in `pipeline` fed by `from`.
pub(crate) fn tee_after(pipeline: &gst::Pipeline, from: &gst::Element) -> gst::Element {
    let tee = gst::ElementFactory::make("tee").build().unwrap();
    pipeline.add(&tee).unwrap();
    from.link(&tee).unwrap();
    tee
}

/// The SRT input, the picture decoded and encoded again into both TAMS Outputs,
/// the AAC as it arrived into the first and encoded again into the second.
fn receiver(port: u16, ctx: &BlockBuildContext, gateways: [&str; 2]) -> gst::Pipeline {
    let pipeline = gst::Pipeline::new();
    let properties = HashMap::from([
        (
            "srt_uri".to_string(),
            PropertyValue::String(format!("srt://127.0.0.1:{port}?mode=listener")),
        ),
        ("decode".to_string(), PropertyValue::Bool(false)),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(2)),
        ("map_audio_by_pid".to_string(), PropertyValue::Bool(true)),
    ]);
    let built = MpegTsSrtInputBuilder
        .build("tsin", &properties, ctx)
        .expect("MPEG-TS/SRT Input block builds");
    let input = common::block::install(&pipeline, &built);

    let original = add_tams_output(&pipeline, ctx, "tams_original", gateways[0]);
    let encoded = add_tams_output(&pipeline, ctx, "tams_encoded", gateways[1]);

    let parse = gst::ElementFactory::make("h264parse").build().unwrap();
    let decoder = gst::ElementFactory::make("avdec_h264").build().unwrap();
    let encoder = x264_with_bframes();
    pipeline.add_many([&parse, &decoder, &encoder]).unwrap();
    gst::Element::link_many([&input["tsin:video_output"], &parse, &decoder, &encoder]).unwrap();
    let video = tee_after(&pipeline, &encoder);
    for tams in [&original.0, &encoded.0] {
        let queue = queue(&pipeline);
        gst::Element::link_many([&video, &queue, tams]).unwrap();
    }

    for k in 0..2 {
        let audio = tee_after(&pipeline, &input[&format!("tsin:audio_output_{k}")]);
        let direct = queue(&pipeline);
        gst::Element::link_many([&audio, &direct, &original.1[k]]).unwrap();

        let id = format!("aenc_{k}");
        let built = AudioEncBuilder
            .build(&id, &HashMap::new(), ctx)
            .expect("Audio Encoder block builds");
        let aenc = common::block::install(&pipeline, &built);
        let decoded = queue(&pipeline);
        let parse = gst::ElementFactory::make("aacparse").build().unwrap();
        let decoder = gst::ElementFactory::make("avdec_aac").build().unwrap();
        pipeline.add_many([&parse, &decoder]).unwrap();
        gst::Element::link_many([
            &audio,
            &decoded,
            &parse,
            &decoder,
            &aenc[&format!("{id}:audioconvert")],
        ])
        .unwrap();
        aenc[&format!("{id}:capsfilter")]
            .link(&encoded.1[k])
            .unwrap();
    }
    pipeline
}

pub(crate) fn assert_no_error(pipeline: &gst::Pipeline, what: &str) {
    let bus = pipeline.bus().unwrap();
    if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
        panic!("the {what} pipeline posted an error: {msg:?}");
    }
}

/// Where the white frames and the beeps of each audio track are in one stored
/// segment (running time, ns).
struct Marks {
    flashes: Vec<i64>,
    beeps: [Vec<i64>; 2],
}

/// Add the elements `description` names to `pipeline`, fed by `pad`.
fn branch(pipeline: &gst::Pipeline, pad: &gst::Pad, description: &str) {
    let bin = gst::parse::bin_from_description(description, true).unwrap();
    pipeline.add(&bin).unwrap();
    bin.sync_state_with_parent().unwrap();
    pad.link(&bin.static_pad("sink").unwrap()).unwrap();
}

/// Demux and decode one segment as a player does, priming samples included.
fn marks(ts: &[u8]) -> Marks {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), ts).unwrap();
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        // A property, not a launch string (#1434).
        .property("location", file.path().to_str().unwrap())
        .build()
        .unwrap();
    let demux = gst::ElementFactory::make("tsdemux").build().unwrap();
    pipeline.add_many([&src, &demux]).unwrap();
    src.link(&demux).unwrap();
    demux.connect_pad_added(|demux, pad| {
        let Some(pipeline) = demux
            .parent()
            .and_then(|p| p.downcast::<gst::Pipeline>().ok())
        else {
            return;
        };
        // tsdemux ends a pad's name with its PID in hex.
        let name = pad.name();
        let description = if name.ends_with("0041") {
            "queue ! h264parse ! avdec_h264 ! videoconvert ! video/x-raw,format=GRAY8 \
             ! appsink name=v sync=false async=false wait-on-eos=false"
                .to_string()
        } else {
            let sink = if name.ends_with("0042") { "a0" } else { "a1" };
            format!(
                "queue ! aacparse ! avdec_aac ! audioconvert \
                 ! audio/x-raw,format=S16LE,layout=interleaved,channels=2 \
                 ! appsink name={sink} sync=false async=false wait-on-eos=false"
            )
        };
        branch(&pipeline, pad, &description);
    });
    pipeline.set_state(gst::State::Playing).unwrap();
    // The samples are pulled after EOS. An appsink that waits on EOS holds it
    // back until they are pulled, hence `wait-on-eos=false` above.
    let bus = pipeline.bus().unwrap();
    let message = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(20),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    assert!(
        matches!(
            message.as_ref().map(|m| m.view()),
            Some(gst::MessageView::Eos(_))
        ),
        "reading a stored segment back: {message:?}"
    );

    let samples = |name: &str| -> Vec<gst::Sample> {
        let Some(sink) = pipeline
            .by_name(name)
            .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())
        else {
            return Vec::new();
        };
        std::iter::from_fn(|| sink.try_pull_sample(gst::ClockTime::ZERO)).collect()
    };
    let flashes = samples("v")
        .iter()
        .filter(|sample| {
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let luma: u64 = map.iter().map(|&v| u64::from(v)).sum();
            luma / map.len() as u64 > 150
        })
        .map(frame_running_ns)
        .collect();
    let beeps = ["a0", "a1"].map(|name| {
        // A beep starts where 20 ms of quiet ends, so one cut in two by a
        // segment boundary is not taken to start at the boundary.
        let mut quiet = 0u32;
        let mut onsets = Vec::new();
        for sample in samples(name) {
            let start = frame_running_ns(&sample);
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let (frames, _) = map.as_chunks::<4>();
            for (n, f) in frames.iter().enumerate() {
                let level = i16::from_le_bytes([f[0], f[1]]).unsigned_abs();
                if level > 8_000 && quiet >= 960 {
                    onsets.push(start + (n as u64 * 1_000_000_000 / RATE) as i64);
                    quiet = 0;
                } else if level < 2_000 {
                    quiet += 1;
                } else if level > 8_000 {
                    quiet = 0;
                }
            }
        }
        onsets
    });
    pipeline.set_state(gst::State::Null).unwrap();
    Marks { flashes, beeps }
}

/// What one TAMS Output stored.
pub(crate) struct Stored {
    /// PES packets per PID, by segment.
    pub(crate) pes: Vec<std::collections::BTreeMap<u16, usize>>,
    /// Beep start minus white frame (ns), per audio track.
    pub(crate) offsets: [Vec<i64>; 2],
}

/// Read every segment back and print what it holds.
pub(crate) fn read_back<B: AsRef<[u8]>>(what: &str, segments: &[(String, B)]) -> Stored {
    let mut stored = Stored {
        pes: Vec::new(),
        offsets: Default::default(),
    };
    for (i, (timerange, bytes)) in segments.iter().enumerate() {
        let pes = pes_per_pid(bytes.as_ref());
        let marks = marks(bytes.as_ref());
        let mut found: [Vec<i64>; 2] = Default::default();
        for &flash in &marks.flashes {
            for (track, beeps) in marks.beeps.iter().enumerate() {
                // The beep of the same second, if this segment has it.
                if let Some(offset) = beeps
                    .iter()
                    .map(|beep| beep - flash)
                    .find(|offset| offset.abs() < 300_000_000)
                {
                    found[track].push(offset);
                }
            }
        }
        let ms: Vec<Vec<f64>> = found
            .iter()
            .map(|t| t.iter().map(|&ns| ns as f64 / 1e6).collect())
            .collect();
        let _ = writeln!(
            std::io::stderr(),
            "#1877 {what}: segment {i} of {} {timerange}: PES per PID {pes:?}; \
             beep minus white frame (ms), track 1 and 2: {ms:?}",
            segments.len()
        );
        for (all, new) in stored.offsets.iter_mut().zip(found) {
            all.extend(new);
        }
        stored.pes.push(pes);
    }
    stored
}

pub(crate) fn median(values: &[i64]) -> i64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

#[test]
#[serial_test::serial(srt)]
fn original_aac_from_an_srt_input_stays_with_the_picture_in_tams_segments() {
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) || !aac_encoder_available() {
        return;
    }
    let runtime = runtime();
    let (original_gateway, _registered, original_segments, _recorded) =
        start_gateway(&runtime, Duration::ZERO);
    let (encoded_gateway, _registered, encoded_segments, _recorded) =
        start_gateway(&runtime, Duration::ZERO);

    let ctx = common::block::context();
    let port = common::listener_port();
    let receiver = receiver(port, &ctx, [&original_gateway, &encoded_gateway]);
    {
        let _guard = runtime.enter();
        common::block::run_setups(&ctx);
    }
    receiver.set_state(gst::State::Playing).unwrap();
    let caller = caller(port);
    caller.pipeline.set_state(gst::State::Playing).unwrap();

    // Send in real time: the input stamps what arrives from when it arrives.
    let started = Instant::now();
    let mut sample = 0;
    for frame in 0..SECONDS * FPS {
        let due = Duration::from_nanos(frame * 1_000_000_000 / FPS);
        std::thread::sleep(due.saturating_sub(started.elapsed()));
        caller.push_frame(frame);
        while sample * FPS <= frame * RATE {
            caller.push_audio(sample);
            sample += 1024;
        }
        assert_no_error(&receiver, "receiving");
        assert_no_error(&caller.pipeline, "sending");
    }
    std::thread::sleep(Duration::from_millis(500));

    for drain in ctx.take_stop_drains() {
        drain();
    }
    receiver.set_state(gst::State::Null).unwrap();
    caller.pipeline.set_state(gst::State::Null).unwrap();
    // Dropping the pipeline lets each uploader flush its last segment.
    drop(receiver);
    std::thread::sleep(Duration::from_secs(2));

    let original = original_segments.lock().unwrap().clone();
    let encoded = encoded_segments.lock().unwrap().clone();
    runtime.shutdown_background();
    let original = read_back("original AAC", &original);
    let encoded = read_back("AAC encoded again", &encoded);

    // Both are printed before either is asserted on.
    for (what, stored) in [("original AAC", &original), ("AAC encoded again", &encoded)] {
        for (track, offsets) in stored.offsets.iter().enumerate() {
            let _ = writeln!(
                std::io::stderr(),
                "#1877 {what}, track {}: {} beeps, median offset {} ms, range {:?} to {:?} ms",
                track + 1,
                offsets.len(),
                if offsets.is_empty() {
                    f64::NAN
                } else {
                    median(offsets) as f64 / 1e6
                },
                offsets.iter().min().map(|&ns| ns as f64 / 1e6),
                offsets.iter().max().map(|&ns| ns as f64 / 1e6),
            );
        }
    }

    for (what, stored) in [("original AAC", &original), ("AAC encoded again", &encoded)] {
        let count = stored.pes.len();
        assert!(count >= 4, "{what}: too few segments: {count}");
        // The first segment can open before the audio caps are known (#1596)
        // and the last is cut where the flow stops. Both are printed above.
        for (i, pes) in stored.pes.iter().enumerate().take(count - 1).skip(1) {
            for pid in PIDS {
                assert!(
                    pes.contains_key(&pid),
                    "{what}: segment {i} of {count} has nothing on PID {pid:#x}: {pes:?}"
                );
            }
        }
        for (track, offsets) in stored.offsets.iter().enumerate() {
            assert!(
                offsets.len() >= 4,
                "{what}, track {}: only {} beeps measured",
                track + 1,
                offsets.len()
            );
        }
    }
    // The median can hide a few bad segments, so the worst beep is bounded
    // too, with the same tolerance: each beep is found with the same accuracy.
    let worst = |offsets: &[i64]| offsets.iter().map(|ns| ns.abs()).max().unwrap();
    for track in 0..2 {
        let worst_original = worst(&original.offsets[track]);
        let worst_encoded = worst(&encoded.offsets[track]);
        assert!(
            worst_original <= worst_encoded + TOLERANCE_NS,
            "track {}: at worst the original AAC is {:.1} ms from the picture, \
             the AAC encoded again {:.1} ms",
            track + 1,
            worst_original as f64 / 1e6,
            worst_encoded as f64 / 1e6
        );
        let original = median(&original.offsets[track]);
        let encoded = median(&encoded.offsets[track]);
        assert!(
            original.abs() <= encoded.abs() + TOLERANCE_NS,
            "track {}: the original AAC is {:.1} ms from the picture, \
             the AAC encoded again {:.1} ms",
            track + 1,
            original as f64 / 1e6,
            encoded as f64 / 1e6
        );
    }
}
