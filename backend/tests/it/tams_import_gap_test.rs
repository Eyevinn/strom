//! Import into TAMS of a file with missing video frames (#1727): in the stored
//! segments, sound and picture keep the offset they have in the file.
//!
//! The flow is the import flow: Media Player (playlist, `eos_at_end`), Video
//! Format, Video Encoder, Audio Encoder and TAMS Output in MPEG-TS, both in
//! real time and with the player's `sync` off into an offline TAMS Output.
//! The file is generated here: a white flash and a beep start together every
//! second, the video has B-frames, and video frames are left out in two places.
//!
//! The offset is measured as in #1701, from each segment's decoded audio: a
//! browser's `decodeAudioData` places a sample by counting from the start, so
//! a jump in the audio timestamps does not move it. The same offset by audio
//! timestamps, and the offset at the Media Player's outputs, are printed to
//! say which part of the flow moved it. For each segment the PCR's PID and the
//! uneven steps in the timestamps are printed too, both as the PES headers
//! have them and as `tsdemux` reads them, to tell wrong stored timestamps from
//! wrongly read ones.
//!
//! The stored timeline is also compared with the file's, both read from the
//! PES headers: no two frames at one time, every frame and each side of a gap
//! where the file has it, and the same length. The file is imported twice
//! over: with its PCR on a PID of its own, and with it on the video, where
//! `mpegtsmux` puts it by default.

use crate::common;
use crate::common::bounded::{run_bounded, Progress};
use crate::common::media_player::run_glib_main_loop;
use crate::tams_output_offline_test::{runtime, start_gateway, x264_with_bframes};
use crate::tams_output_test::ts_timeline::{pes_per_pid, pes_timestamps};

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::{
    MediaPlayerKey, MediaPlayerState, MEDIA_PLAYER_REGISTRY,
};
use strom_types::events::TamsWriteResult;
use strom_types::{Flow, Link, PropertyValue, StromEvent};
use tokio::sync::broadcast::error::TryRecvError;

pub(crate) const REQUIRED: &[&str] = &[
    "appsrc",
    "appsink",
    "filesrc",
    "filesink",
    "uridecodebin3",
    "clocksync",
    "videoconvert",
    "videoscale",
    "x264enc",
    "h264parse",
    "avdec_h264",
    "audioconvert",
    "audioresample",
    "avenc_aac",
    "aacparse",
    "avdec_aac",
    "mpegtsmux",
    "tsdemux",
];

const WIDTH: usize = 320;
const HEIGHT: usize = 180;
pub(crate) const FPS: u64 = 50;
/// 12 s.
pub(crate) const FRAMES: u64 = 600;
/// A flash and a beep last 100 ms.
const FLASH_FRAMES: u64 = 5;
const RATE: u64 = 48_000;
const BEEP_LEN: u64 = RATE / 10;
/// The frames left out in the gap cases: 25 in each place, clear of a flash.
const GAPS: [Range<u64>; 2] = [110..135, 360..385];
pub(crate) const VIDEO_PID: u16 = 0x41;
pub(crate) const AUDIO_PID: u16 = 0x42;
/// Where TAMS Output puts the PCR: a PID that carries nothing else.
const PCR_PID: u16 = 0x100;
pub(crate) const TOLERANCE_NS: i64 = 10_000_000;
/// A sample louder than this is part of a beep.
const LOUD: u16 = 8_000;
/// The quiet that comes before a beep's start: 20 ms.
const QUIET: usize = 960;
const DEADLINE: Duration = Duration::from_secs(30);

fn frame_ns(frame: u64) -> u64 {
    frame * 1_000_000_000 / FPS
}

fn samples_ns(samples: u64) -> u64 {
    samples * 1_000_000_000 / RATE
}

/// Write the MPEG-TS file: `FRAMES` frames of video less those in `gaps`, and
/// unbroken audio of the same length. With `pcr_on_video` the PCR is where
/// `mpegtsmux` puts it by default, else on a PID of its own.
pub(crate) fn write_source(path: &Path, gaps: &[Range<u64>], pcr_on_video: bool) {
    let video_caps = gst::Caps::builder("video/x-raw")
        .field("format", "I420")
        .field("width", WIDTH as i32)
        .field("height", HEIGHT as i32)
        .field("framerate", gst::Fraction::new(FPS as i32, 1))
        .build();
    let audio_caps = gst::Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("layout", "interleaved")
        .field("rate", RATE as i32)
        .field("channels", 2i32)
        .field("channel-mask", gst::Bitmask::new(0x3))
        .build();
    let appsrc = |caps: &gst::Caps| {
        gstreamer_app::AppSrc::builder()
            .caps(caps)
            .format(gst::Format::Time)
            .max_bytes(0)
            .build()
    };
    let make = |factory: &str| gst::ElementFactory::make(factory).build().unwrap();
    let (video, audio) = (appsrc(&video_caps), appsrc(&audio_caps));
    let video_encoder = x264_with_bframes();
    let video_parser = make("h264parse");
    let video_queue = make("queue");
    let convert = make("audioconvert");
    let audio_encoder = make("avenc_aac");
    let audio_parser = make("aacparse");
    let audio_queue = make("queue");
    let mux = make("mpegtsmux");
    // On the video, the missing frames are a hole in the PCR, and `tsdemux`
    // moves every stream's timestamps behind the hole
    // (docs/UPSTREAM_NOTES.md).
    if !pcr_on_video {
        mux.set_property(
            "prog-map",
            gst::Structure::builder("program_map")
                .field("PCR_1", i32::from(PCR_PID))
                .build(),
        );
    }
    let sink = make("filesink");
    // A property, not a launch string (#1434).
    sink.set_property("location", path.to_str().unwrap());

    let pipeline = gst::Pipeline::new();
    let video_chain = [
        video.upcast_ref::<gst::Element>(),
        &video_encoder,
        &video_parser,
        &video_queue,
        &mux,
    ];
    let audio_chain = [
        audio.upcast_ref::<gst::Element>(),
        &convert,
        &audio_encoder,
        &audio_parser,
        &audio_queue,
    ];
    pipeline
        .add_many(video_chain.iter().chain(audio_chain.iter()).copied())
        .unwrap();
    pipeline.add(&sink).unwrap();
    gst::Element::link_many(video_chain).unwrap();
    gst::Element::link_many(audio_chain).unwrap();
    audio_queue.link(&mux).unwrap();
    mux.link(&sink).unwrap();

    let reordered = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&reordered);
    video_encoder.static_pad("src").unwrap().add_probe(
        gst::PadProbeType::BUFFER,
        move |_, info| {
            if let Some(gst::PadProbeData::Buffer(b)) = info.data.as_ref() {
                if b.dts().is_some() && b.dts() != b.pts() {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            }
            gst::PadProbeReturn::Ok
        },
    );

    pipeline.set_state(gst::State::Playing).unwrap();
    for frame in (0..FRAMES).filter(|f| !gaps.iter().any(|g| g.contains(f))) {
        let luma = if frame % FPS < FLASH_FRAMES { 235 } else { 16 };
        let mut data = vec![128u8; WIDTH * HEIGHT * 3 / 2];
        data[..WIDTH * HEIGHT].fill(luma);
        let mut buffer = gst::Buffer::from_mut_slice(data);
        {
            let buffer = buffer.get_mut().unwrap();
            buffer.set_pts(gst::ClockTime::from_nseconds(frame_ns(frame)));
            buffer.set_duration(gst::ClockTime::from_nseconds(frame_ns(1)));
        }
        video.push_buffer(buffer).expect("video appsrc");
    }
    video.end_of_stream().expect("video EOS");

    let total = FRAMES / FPS * RATE;
    let mut at = 0;
    while at < total {
        let len = 1024.min(total - at);
        let mut data = Vec::with_capacity(len as usize * 4);
        for n in at..at + len {
            let into = n % RATE;
            let value = if into < BEEP_LEN {
                // Cosine: full level from the first sample.
                let turns = into as f64 * 1_000.0 / RATE as f64;
                ((turns * std::f64::consts::TAU).cos() * 26_000.0) as i16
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
        audio.push_buffer(buffer).expect("audio appsrc");
        at += len;
    }
    audio.end_of_stream().expect("audio EOS");

    let msg = pipeline
        .bus()
        .unwrap()
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .expect("writing the source file finishes");
    assert!(matches!(msg.view(), gst::MessageView::Eos(_)), "{msg:?}");
    pipeline.set_state(gst::State::Null).unwrap();
    assert!(
        reordered.load(Ordering::SeqCst) > 0,
        "the source video has no B-frames"
    );
}

/// The picture and sound of one stretch of media, on one timeline.
#[derive(Default)]
pub(crate) struct Heard {
    /// Each frame's time and whether it is white.
    pub(crate) frames: Vec<(i64, bool)>,
    /// The first channel of the audio, all buffers one after another.
    samples: Vec<i16>,
    /// Where each audio buffer starts in `samples`, and its time.
    buffers: Vec<(usize, i64)>,
}

impl Heard {
    /// Where each flash starts.
    fn flashes(&mut self) -> Vec<i64> {
        self.frames.sort_unstable();
        self.frames
            .windows(2)
            .filter(|w| !w[0].1 && w[1].1)
            .map(|w| w[1].0)
            .collect()
    }

    /// Where each beep starts, as `(by sample count, by timestamp)`.
    fn beeps(&self) -> Vec<(i64, i64)> {
        let Some(&(_, first)) = self.buffers.first() else {
            return Vec::new();
        };
        let mut quiet = 0;
        let mut found = Vec::new();
        for (at, sample) in self.samples.iter().enumerate() {
            if sample.unsigned_abs() <= LOUD {
                quiet += 1;
                continue;
            }
            if quiet >= QUIET {
                let counted = first + samples_ns(at as u64) as i64;
                let n = self.buffers.partition_point(|&(start, _)| start <= at) - 1;
                let (start, time) = self.buffers[n];
                found.push((counted, time + samples_ns((at - start) as u64) as i64));
            }
            quiet = 0;
        }
        found
    }

    /// Each flash with the beep nearest to it.
    pub(crate) fn pairs(&mut self) -> Vec<Pair> {
        let flashes = self.flashes();
        let beeps = self.beeps();
        flashes
            .into_iter()
            .filter_map(|flash| {
                let &(counted, stamped) = beeps.iter().min_by_key(|b| (b.0 - flash).abs())?;
                ((counted - flash).abs() < 500_000_000).then_some(Pair {
                    at: flash,
                    counted: counted - flash,
                    stamped: stamped - flash,
                })
            })
            .collect()
    }
}

/// How long after a flash its beep starts.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pair {
    /// The flash's time.
    pub(crate) at: i64,
    /// By counting samples from the start of the audio, as `decodeAudioData`
    /// places them.
    pub(crate) counted: i64,
    /// By the audio timestamps.
    pub(crate) stamped: i64,
}

fn running_ns(sample: &gst::Sample) -> i64 {
    let segment = sample
        .segment()
        .and_then(|s| s.downcast_ref::<gst::ClockTime>())
        .expect("a time segment");
    let ns = |t: Option<gst::ClockTime>| t.map_or(0, |t| t.nseconds() as i64);
    let pts = sample.buffer().and_then(|b| b.pts()).expect("a PTS");
    pts.nseconds() as i64 - ns(segment.start()) - ns(segment.offset()) + ns(segment.base())
}

/// Demux and decode the MPEG-TS file at `path`.
pub(crate) fn decode(path: &Path) -> Heard {
    decode_with(path, "tsdemux")
}

/// [`decode`] through the demuxer `demux`.
pub(crate) fn decode_with(path: &Path, demux: &str) -> Heard {
    let pipeline = gst::parse::launch(&format!(
        "filesrc name=src ! {demux} name=d \
         d. ! video/x-h264 ! queue ! h264parse ! avdec_h264 ! videoconvert \
         ! video/x-raw,format=GRAY8 ! appsink name=v sync=false \
         d. ! audio/mpeg ! queue ! aacparse ! avdec_aac ! audioconvert \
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
    pipeline.set_state(gst::State::Playing).unwrap();

    let bus = pipeline.bus().unwrap();
    let deadline = Instant::now() + DEADLINE;
    let mut heard = Heard::default();
    while !(video.is_eos() && audio.is_eos()) {
        assert!(Instant::now() < deadline, "no end of stream from {path:?}");
        if let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
            panic!("cannot read {path:?} back: {msg:?}");
        }
        if let Some(sample) = video.try_pull_sample(gst::ClockTime::from_mseconds(5)) {
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let sum: u64 = map.as_slice().iter().map(|&v| u64::from(v)).sum();
            let white = sum / map.len().max(1) as u64 > 128;
            heard.frames.push((running_ns(&sample), white));
        }
        if let Some(sample) = audio.try_pull_sample(gst::ClockTime::from_mseconds(5)) {
            let map = sample.buffer().unwrap().map_readable().unwrap();
            let (frames, _) = map.as_slice().as_chunks::<4>();
            heard
                .buffers
                .push((heard.samples.len(), running_ns(&sample)));
            heard
                .samples
                .extend(frames.iter().map(|f| i16::from_le_bytes([f[0], f[1]])));
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
    heard
}

/// The running time of a buffer on `pad`.
fn pad_running_ns(pad: &gst::Pad, buffer: &gst::Buffer) -> Option<i64> {
    let event = pad.sticky_event::<gst::event::Segment>(0)?;
    let segment = event.segment().downcast_ref::<gst::ClockTime>()?;
    Some(segment.to_running_time(buffer.pts()?)?.nseconds() as i64)
}

/// Record what leaves the Media Player, into `heard`. Test-only probes.
fn tap_player(video: &gst::Pad, audio: &gst::Pad, heard: &Arc<Mutex<Heard>>) {
    let seen = Arc::clone(heard);
    video.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        if let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_ref() {
            if let (Some(time), Ok(map)) = (pad_running_ns(pad, buffer), buffer.map_readable()) {
                // The first plane of the decoder's planar YUV is luma.
                let luma = &map[..map.len().min(WIDTH * HEIGHT)];
                let sum: u64 = luma.iter().map(|&v| u64::from(v)).sum();
                let white = sum / luma.len().max(1) as u64 > 128;
                seen.lock().unwrap().frames.push((time, white));
            }
        }
        gst::PadProbeReturn::Ok
    });
    let seen = Arc::clone(heard);
    audio.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_ref() else {
            return gst::PadProbeReturn::Ok;
        };
        let (Some(time), Some(caps), Ok(map)) = (
            pad_running_ns(pad, buffer),
            pad.current_caps(),
            buffer.map_readable(),
        ) else {
            return gst::PadProbeReturn::Ok;
        };
        let structure = caps.structure(0).unwrap();
        let channels = structure.get::<i32>("channels").unwrap_or(2).max(1) as usize;
        let planar = matches!(structure.get::<&str>("layout"), Ok("non-interleaved"));
        let values: Vec<i16> = match structure.get::<&str>("format") {
            Ok("F32LE") => map
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| (f32::from_le_bytes(*b) * 32_767.0) as i16)
                .collect(),
            Ok("S16LE") => map
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect(),
            // Not read: the tap then reports no beeps.
            _ => Vec::new(),
        };
        let mut heard = seen.lock().unwrap();
        let start = heard.samples.len();
        heard.buffers.push((start, time));
        if planar {
            let first = &values[..values.len() / channels];
            heard.samples.extend_from_slice(first);
        } else {
            heard.samples.extend(values.iter().step_by(channels));
        }
        gst::PadProbeReturn::Ok
    });
}

/// Where the first buffer of one point of the flow was seen: the time since
/// the playlist was set, and its running time.
type Arrival = (&'static str, Arc<OnceLock<(Duration, Option<i64>)>>);

/// Note when the first video and audio buffers leave the Media Player and the
/// encoders' side of the flow, up to TAMS Output's inputs, to say where the
/// audio was held back if the first segment lacks it (#1755). Test-only probes
/// that remove themselves after one buffer.
fn watch_first_buffers(player: &MediaPlayerState, since: Instant) -> Vec<Arrival> {
    let video = player.video_appsrcs[0].clone().upcast::<gst::Element>();
    let audio = player.audio_appsrcs[0].clone().upcast::<gst::Element>();
    let mut flow = video.clone().upcast::<gst::Object>();
    while let Some(parent) = flow.parent() {
        flow = parent;
    }
    let by_name = |name: &str| {
        flow.downcast_ref::<gst::Bin>()
            .and_then(|bin| bin.by_name(name))
    };
    let points = [
        ("player video", Some(video)),
        ("TAMS Output video input", by_name("tams:video_input_0")),
        ("player audio", Some(audio)),
        ("audio encoder", by_name("aenc:encoder")),
        ("TAMS Output audio input", by_name("tams:audio_input_0")),
    ];
    points
        .into_iter()
        .map(|(point, element)| {
            let first: Arc<OnceLock<(Duration, Option<i64>)>> = Arc::default();
            match element.and_then(|e| e.static_pad("src")) {
                Some(pad) => {
                    let seen = Arc::clone(&first);
                    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                        if let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_ref() {
                            let _ = seen.set((since.elapsed(), pad_running_ns(pad, buffer)));
                        }
                        gst::PadProbeReturn::Remove
                    });
                }
                None => report(format!("no pad to watch for {point}")),
            }
            (point, first)
        })
        .collect()
}

pub(crate) fn block(
    id: &str,
    definition: &str,
    properties: Vec<(&str, PropertyValue)>,
) -> strom_types::BlockInstance {
    strom_types::BlockInstance {
        id: id.to_string(),
        block_definition_id: definition.to_string(),
        name: None,
        properties: properties
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<HashMap<_, _>>(),
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    }
}

/// The import flow. `offline`: the player unpaced and TAMS Output offline.
pub(crate) fn import_flow(gateway: &str, offline: bool) -> Flow {
    let mut flow = Flow::new("tams_import_gap");
    let mut tams = vec![
        ("gateway_url", PropertyValue::String(gateway.to_string())),
        ("container", PropertyValue::String("mpegts".to_string())),
        ("segment_duration_ms", PropertyValue::UInt(5_000)),
        ("offline", PropertyValue::Bool(offline)),
    ];
    if offline {
        tams.push((
            "offline_start_tai",
            PropertyValue::String("1700000000:0".to_string()),
        ));
    }
    flow.blocks = vec![
        block(
            "player",
            "builtin.media_player",
            vec![
                ("decode", PropertyValue::Bool(true)),
                ("sync", PropertyValue::Bool(!offline)),
                ("loop_playlist", PropertyValue::Bool(false)),
                ("eos_at_end", PropertyValue::Bool(true)),
            ],
        ),
        block("format", "builtin.videoformat", vec![]),
        block("venc", "builtin.videoenc", vec![]),
        block("aenc", "builtin.audioenc", vec![]),
        block("tams", "builtin.tams_output", tams),
    ];
    flow.links = [
        ("player:video_out", "format:video_in"),
        ("format:video_out", "venc:video_in"),
        ("venc:encoded_out", "tams:video_in_0"),
        ("player:audio_out", "aenc:audio_in"),
        ("aenc:encoded_out", "tams:audio_in_0"),
    ]
    .into_iter()
    .map(|(from, to)| Link {
        from: from.to_string(),
        to: to.to_string(),
    })
    .collect();
    flow
}

/// The error lines GStreamer's GL and VideoToolbox categories have logged in
/// this process, collected by [`collect_gl_errors`].
static GL_ERRORS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Start collecting them, once per process. A GL converter posts only "Failed
/// to convert video buffer"; why is in its log (#1750).
fn collect_gl_errors() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = gst::log::add_log_function(|category, level, _, _, _, _, message| {
            let name = category.name();
            if level != gst::DebugLevel::Error
                || !(name.starts_with("gl") || name.starts_with("vtdec"))
            {
                return;
            }
            if let (Some(text), Ok(mut lines)) = (message.get(), GL_ERRORS.lock()) {
                if lines.len() < 40 {
                    lines.push(format!("{name}: {text}"));
                }
            }
        });
        for name in ["gl*", "vtdec*"] {
            gst::log::set_threshold_for_name(name, gst::DebugLevel::Error);
        }
    });
}

/// One line per element of `bin`: its factory, the caps on its pads, which
/// name the memory type, and the GL context of an element that has one.
fn describe_elements(bin: &gst::Bin) -> String {
    let mut out = String::new();
    for element in bin.iterate_recurse().into_iter().flatten() {
        let factory = element.factory().map(|f| f.name().to_string());
        let pads: Vec<String> = element
            .pads()
            .iter()
            .filter_map(|p| Some(format!("{}={}", p.name(), p.current_caps()?)))
            .collect();
        let context = element
            .find_property("context")
            .filter(|p| p.flags().contains(gst::glib::ParamFlags::READABLE))
            .and_then(|_| {
                element
                    .property_value("context")
                    .get::<Option<gst::Object>>()
                    .ok()
                    .flatten()
            })
            .map(|c| format!(" context={}", c.name()))
            .unwrap_or_default();
        out.push_str(&format!(
            "\n  {} [{}]{context} {}",
            element.name(),
            factory.as_deref().unwrap_or("-"),
            pads.join(" ")
        ));
    }
    out
}

/// What a `PipelineError` leaves out: the element that posted it, the elements
/// of the flow and of the player's decode pipeline, and the GL errors logged.
fn failure_report(source: Option<&str>, player: &MediaPlayerState) -> String {
    let mut flow = player.video_appsrcs[0].clone().upcast::<gst::Object>();
    while let Some(parent) = flow.parent() {
        flow = parent;
    }
    let flow = flow
        .downcast_ref::<gst::Bin>()
        .map(describe_elements)
        .unwrap_or_default();
    let decode = player
        .internal_pipeline
        .read()
        .unwrap()
        .as_ref()
        .map(|p| describe_elements(p.upcast_ref()))
        .unwrap_or_default();
    let logged = GL_ERRORS.lock().map(|l| l.join("\n  ")).unwrap_or_default();
    format!(
        "posted by {}\nflow:{flow}\ndecode pipeline:{decode}\nGL errors logged:\n  {logged}",
        source.unwrap_or("an unnamed element")
    )
}

/// The start of a TAMS timerange `[s:ns_s:ns)`, in nanoseconds.
pub(crate) fn start_ns(timerange: &str) -> i64 {
    let start = timerange.trim_start_matches(['[', '(']);
    let start = start.split('_').next().unwrap();
    let (s, ns) = start.split_once(':').expect("a start in the timerange");
    s.parse::<i64>().unwrap() * 1_000_000_000 + ns.parse::<i64>().unwrap()
}

pub(crate) fn ms(ns: i64) -> f64 {
    ns as f64 / 1e6
}

fn report(line: String) {
    // Not `println!`: libtest captures that for a passing test (#1528).
    let _ = writeln!(std::io::stderr(), "tams_import_gap: {line}");
}

/// `a - b` of two 33-bit timestamps, the short way round.
fn ticks_between(a: u64, b: u64) -> i64 {
    const WRAP: i64 = 1 << 33;
    (a as i64 - b as i64 + WRAP / 2).rem_euclid(WRAP) - WRAP / 2
}

/// The PIDs that carry a PCR in `ts`, each with the longest step between two of
/// its PCRs in milliseconds.
fn pcr_pids(ts: &[u8]) -> BTreeMap<u16, i64> {
    let mut last = HashMap::new();
    let mut longest = BTreeMap::new();
    for p in ts.as_chunks::<188>().0 {
        // An adaptation field with a PCR.
        if p[3] & 0x20 == 0 || p[4] < 7 || p[5] & 0x10 == 0 {
            continue;
        }
        let pid = u16::from_be_bytes([p[1] & 0x1f, p[2]]);
        let base = p[6..11].iter().fold(0u64, |v, &b| (v << 8) | u64::from(b)) >> 7;
        let step = longest.entry(pid).or_insert(0);
        if let Some(prev) = last.insert(pid, base) {
            *step = (ticks_between(base, prev) / 90).max(*step);
        }
    }
    longest
}

/// The PCR PID that the PMT of `ts` names. PAT and PMT each fit one packet.
fn pmt_pcr_pid(ts: &[u8]) -> Option<u16> {
    // The first section that starts on `pid`.
    let section = |pid: u16| {
        ts.as_chunks::<188>().0.iter().find_map(|p| {
            let starts = p[1] & 0x40 != 0 && p[3] & 0x10 != 0;
            if !starts || u16::from_be_bytes([p[1] & 0x1f, p[2]]) != pid {
                return None;
            }
            let mut at = 4;
            if p[3] & 0x20 != 0 {
                at += 1 + usize::from(p[4]);
            }
            // The pointer field.
            at += 1 + usize::from(p[at]);
            Some(&p[at..])
        })
    };
    let pat = section(0)?;
    // The header is 8 bytes, the CRC 4; program number 0 is the network PID.
    let end = 3 + usize::from(u16::from_be_bytes([pat[1] & 0x0f, pat[2]])) - 4;
    let pmt_pid = pat[8..end]
        .chunks(4)
        .find(|e| e[..2] != [0, 0])
        .map(|e| u16::from_be_bytes([e[2] & 0x1f, e[3]]))?;
    let pmt = section(pmt_pid)?;
    Some(u16::from_be_bytes([pmt[8] & 0x1f, pmt[9]]))
}

/// The first places where two neighbours in `times` are not `usual` apart, in
/// milliseconds.
fn uneven(mut times: Vec<i64>, usual: i64) -> Vec<String> {
    times.sort_unstable();
    times
        .windows(2)
        .filter(|w| (w[1] - w[0] - usual).abs() > 1_000_000)
        .take(8)
        .map(|w| format!("{:.1}->{:.1}", ms(w[0]), ms(w[1])))
        .collect()
}

/// Print a segment's video and audio timestamps as its PES headers have them
/// and as `tsdemux` reads them, all from the first video frame.
fn report_timeline(case: &str, timerange: &str, ts: &[u8], heard: &Heard) {
    let pes = pes_timestamps(ts);
    let Some(pes_start) = pes.iter().filter(|p| p.0 == VIDEO_PID).map(|p| p.1).min() else {
        return;
    };
    let in_pes = |pid: u16| -> Vec<i64> {
        pes.iter()
            .filter(|p| p.0 == pid)
            .map(|p| ticks_between(p.1, pes_start) * 100_000 / 9)
            .collect()
    };
    let start = heard.frames.iter().map(|f| f.0).min().unwrap_or(0);
    let video: Vec<i64> = heard.frames.iter().map(|f| f.0 - start).collect();
    let audio: Vec<i64> = heard.buffers.iter().map(|b| b.1 - start).collect();
    let (pes_video, pes_audio) = (in_pes(VIDEO_PID), in_pes(AUDIO_PID));
    let video_frame = frame_ns(1) as i64;
    let audio_frame = samples_ns(1024) as i64;
    report(format!(
        "{case}: segment {timerange}: first audio at {:?} ms (PES), {:?} ms (tsdemux)",
        pes_audio.iter().min().map(|&t| ms(t)),
        audio.iter().min().map(|&t| ms(t))
    ));
    report(format!(
        "{case}: segment {timerange}: uneven video steps, PES {:?}, tsdemux {:?}",
        uneven(pes_video, video_frame),
        uneven(video, video_frame)
    ));
    report(format!(
        "{case}: segment {timerange}: uneven audio steps, PES {:?}, tsdemux {:?}",
        uneven(pes_audio, audio_frame),
        uneven(audio, audio_frame)
    ));
}

/// The PTS of every PES packet of `pid` in `files`, in nanoseconds from
/// `base` (90 kHz ticks), in order of time.
fn pes_times<'a>(files: impl IntoIterator<Item = &'a [u8]>, pid: u16, base: u64) -> Vec<i64> {
    let mut times: Vec<i64> = files
        .into_iter()
        .flat_map(pes_timestamps)
        .filter(|p| p.0 == pid)
        .map(|p| ticks_between(p.1, base) * 100_000 / 9)
        .collect();
    times.sort_unstable();
    times
}

/// The two frames on either side of each gap in `times`.
fn gap_edges(times: &[i64]) -> Vec<(i64, i64)> {
    times
        .windows(2)
        .filter(|w| w[1] - w[0] > 100_000_000)
        .map(|w| (w[0], w[1]))
        .collect()
}

/// How the video timestamps of the stored segments differ from the file's,
/// each counted from its own first frame. Empty when they do not.
fn video_timeline_faults(file: &[i64], stored: &[i64]) -> Vec<String> {
    let mut faults = Vec::new();
    let (Some(&file_first), Some(&file_last)) = (file.first(), file.last()) else {
        return vec!["no video timestamps in the file".to_string()];
    };
    let (Some(&stored_first), Some(&stored_last)) = (stored.first(), stored.last()) else {
        return vec!["no video timestamps stored".to_string()];
    };
    let file: Vec<i64> = file.iter().map(|t| t - file_first).collect();
    let stored: Vec<i64> = stored.iter().map(|t| t - stored_first).collect();

    let repeated: Vec<f64> = stored
        .windows(2)
        .filter(|w| w[1] - w[0] < 1_000_000)
        .map(|w| ms(w[1]))
        .collect();
    if !repeated.is_empty() {
        faults.push(format!(
            "{} frames share a PTS with the one before, first at (ms) {:?}",
            repeated.len(),
            &repeated[..repeated.len().min(8)]
        ));
    }

    let (length, file_length) = (stored_last - stored_first, file_last - file_first);
    if (length - file_length).abs() > TOLERANCE_NS {
        faults.push(format!(
            "stored length {:.1} ms, the file's {:.1} ms",
            ms(length),
            ms(file_length)
        ));
    }

    let (edges, file_edges) = (gap_edges(&stored), gap_edges(&file));
    let moved = |a: i64, b: i64| (a - b).abs() > TOLERANCE_NS;
    if edges.len() != file_edges.len()
        || edges
            .iter()
            .zip(&file_edges)
            .any(|(s, f)| moved(s.0, f.0) || moved(s.1, f.1))
    {
        let in_ms = |e: &[(i64, i64)]| -> Vec<(f64, f64)> {
            e.iter().map(|&(a, b)| (ms(a), ms(b))).collect()
        };
        faults.push(format!(
            "gaps (ms) stored {:?}, in the file {:?}",
            in_ms(&edges),
            in_ms(&file_edges)
        ));
    }

    // Frame by frame when all are stored; a paced player may drop a few, and
    // then each stored one has to be where some frame of the file is.
    let all = stored.len() == file.len();
    let off: Vec<String> = stored
        .iter()
        .enumerate()
        .filter_map(|(i, &t)| {
            let want = if all {
                file[i]
            } else {
                *file.iter().min_by_key(|&&f| (f - t).abs())?
            };
            ((t - want).abs() > TOLERANCE_NS)
                .then(|| format!("frame {i}: {:.1} for {:.1}", ms(t), ms(want)))
        })
        .collect();
    if !off.is_empty() {
        faults.push(format!(
            "{} of {} stored frames ({} in the file) are elsewhere (ms), first {:?}",
            off.len(),
            stored.len(),
            file.len(),
            &off[..off.len().min(8)]
        ));
    }
    faults
}

/// CPU seconds of this process so far, user and system, from `/proc` (Linux).
fn process_cpu_seconds() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // utime and stime are the 12th and 13th field after the name, in ticks of
    // which there are 100 a second.
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    Some((user + system) as f64 / 100.0)
}

/// The `/proc` directory of the thread on which the player's `tsdemux` reads
/// its source (Linux).
fn demux_thread(player: &MediaPlayerState) -> Option<PathBuf> {
    let demux = player
        .internal_pipeline
        .read()
        .ok()?
        .as_ref()?
        .iterate_recurse()
        .into_iter()
        .flatten()
        .find(|e| e.factory().is_some_and(|f| f.name() == "tsdemux"))?;
    // A thread's name is its task's, cut to 15 bytes.
    let name: String = format!("{}:sink", demux.name()).chars().take(15).collect();
    std::fs::read_dir("/proc/self/task")
        .ok()?
        .flatten()
        .map(|task| task.path())
        .find(|task| {
            std::fs::read_to_string(task.join("comm")).is_ok_and(|comm| comm.trim_end() == name)
        })
}

/// CPU milliseconds so far of the thread at `task`.
fn thread_cpu_ms(task: &Path) -> Option<f64> {
    let schedstat = std::fs::read_to_string(task.join("schedstat")).ok()?;
    let ns: u64 = schedstat.split_whitespace().next()?.parse().ok()?;
    Some(ns as f64 / 1e6)
}

/// Import a file with the video frames in `gaps` left out and compare the
/// stored segments with the file.
fn import(progress: &Progress, offline: bool, gaps: &[Range<u64>], pcr_on_video: bool) {
    let case = format!(
        "offline={offline} gaps={} pcr_on_video={pcr_on_video}",
        gaps.len()
    );
    progress.at("writing the source file");
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.ts");
    write_source(&source, gaps, pcr_on_video);
    let frames_in_file = FRAMES - gaps.iter().map(|g| g.end - g.start).sum::<u64>();
    collect_gl_errors();

    let source_ts = std::fs::read(&source).unwrap();
    let mut source_heard = decode(&source);
    report_timeline(&case, "of the source file", &source_ts, &source_heard);
    // The offset the file has, from a copy `tsdemux` reads as it was written.
    let file = if pcr_on_video {
        let reference = dir.path().join("reference.ts");
        write_source(&reference, gaps, false);
        decode(&reference).pairs()
    } else {
        source_heard.pairs()
    };
    assert!(file.len() >= 8, "{case}: flashes in the file: {file:?}");
    let file_offset = file[0].counted;
    for pair in &file {
        assert!(
            (pair.counted - file_offset).abs() <= TOLERANCE_NS,
            "{case}: the generated file has no steady offset: {file:?}"
        );
    }

    progress.at("starting the flow");
    run_glib_main_loop();
    let runtime = runtime();
    let (gateway, _registered, segments, _recorded) = start_gateway(&runtime, Duration::ZERO);
    let flow = import_flow(&gateway, offline);
    let flow_id = flow.id;
    let guard = runtime.enter();
    let state = common::state::with_media(dir.path());
    let mut events = state.events().subscribe();
    runtime.block_on(async {
        tokio::time::timeout(DEADLINE, state.upsert_flow(flow))
            .await
            .expect("upsert_flow did not answer")
            .expect("upsert_flow failed");
        tokio::time::timeout(DEADLINE, state.start_flow(&flow_id))
            .await
            .expect("start_flow did not answer")
            .expect("start_flow failed");
    });
    // Until the flow plays, the player has no clock.
    std::thread::sleep(Duration::from_secs(1));
    let player = MEDIA_PLAYER_REGISTRY
        .get(&MediaPlayerKey {
            flow_id,
            block_id: "player".to_string(),
        })
        .expect("the Media Player registered");
    let at_player = Arc::new(Mutex::new(Heard::default()));
    tap_player(
        &player.video_appsrcs[0].static_pad("src").unwrap(),
        &player.audio_appsrcs[0].static_pad("src").unwrap(),
        &at_player,
    );

    let arrivals = watch_first_buffers(&player, Instant::now());

    progress.at("playing the file");
    let uri = gst::glib::filename_to_uri(&source, None)
        .unwrap()
        .to_string();
    let cpu_before = process_cpu_seconds();
    player.set_playlist(vec![uri]);
    player.goto(0).expect("goto failed");

    // What the player says about itself while it imports.
    let (mut duration, mut position) = (None, None);
    let (mut demux, mut demux_cpu) = (None, None);
    // Offline reports the end of the write; live only the end of stream.
    let deadline = Instant::now() + DEADLINE;
    loop {
        assert!(Instant::now() < deadline, "{case}: the import did not end");
        duration = player.duration().or(duration);
        position = player.position().max(position);
        demux = demux.or_else(|| demux_thread(&player));
        demux_cpu = demux.as_deref().and_then(thread_cpu_ms).or(demux_cpu);
        match events.try_recv() {
            Ok(StromEvent::PipelineEos { flow_id: f }) if f == flow_id && !offline => break,
            Ok(StromEvent::TamsWriteFinished {
                flow_id: f,
                result,
                reason,
                ..
            }) if f == flow_id => {
                assert_eq!(result, TamsWriteResult::Complete, "{case}: {reason:?}");
                break;
            }
            Ok(StromEvent::PipelineError { error, source, .. }) => panic!(
                "{case}: {error}\n{}",
                failure_report(source.as_deref(), &player)
            ),
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(20)),
            Err(TryRecvError::Closed) => panic!("{case}: event channel closed"),
        }
    }

    report(format!(
        "{case}: during the import: duration {:?} ms, last position {:?} ms",
        duration.map(|ns| ns / 1_000_000),
        position.map(|ns| ns / 1_000_000)
    ));
    let cpu = process_cpu_seconds()
        .zip(cpu_before)
        .map(|(after, before)| after - before);
    report(format!(
        "{case}: CPU over the import: process {cpu:?} s (with the tests beside it), \
         demuxer thread {demux_cpu:?} ms"
    ));

    progress.at("stopping the flow");
    runtime.block_on(async {
        tokio::time::timeout(DEADLINE, state.stop_flow(&flow_id))
            .await
            .expect("stop_flow did not answer")
            .expect("stop_flow failed");
    });
    drop(guard);
    for (point, first) in &arrivals {
        let line = match first.get() {
            Some((after, running)) => format!(
                "after {:.0} ms, running time {:?} ms",
                after.as_secs_f64() * 1e3,
                running.map(ms)
            ),
            None => "never".to_string(),
        };
        report(format!("{case}: first buffer at {point}: {line}"));
    }

    // Every segment: until each frame of the file is stored. A paced player
    // may drop a frame or two on a loaded machine, so after a quiet spell a
    // few short are accepted.
    progress.at("waiting for every segment");
    let stored_frames = || -> usize {
        segments
            .lock()
            .unwrap()
            .iter()
            .map(|(_, ts)| pes_per_pid(ts).get(&VIDEO_PID).copied().unwrap_or(0))
            .sum()
    };
    let started = Instant::now();
    let mut last = (0, Instant::now());
    while stored_frames() < frames_in_file as usize {
        let n = stored_frames();
        if n != last.0 {
            last = (n, Instant::now());
        }
        if last.1.elapsed() > Duration::from_secs(5) || started.elapsed() > Duration::from_secs(15)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let stored = stored_frames();
    assert!(
        stored + 5 >= frames_in_file as usize,
        "{case}: {stored} of {frames_in_file} frames stored"
    );

    {
        let heard = at_player.lock().unwrap();
        let start = heard.frames.iter().map(|f| f.0).min().unwrap_or(0);
        let video = heard.frames.iter().map(|f| f.0 - start).collect();
        let steps = uneven(video, frame_ns(1) as i64);
        report(format!(
            "{case}: player output, uneven video steps {steps:?}"
        ));
    }
    for pair in at_player.lock().unwrap().pairs() {
        report(format!(
            "{case}: player output, flash at {:.0} ms: beep {:.1} ms after (by timestamp {:.1})",
            ms(pair.at),
            ms(pair.counted),
            ms(pair.stamped)
        ));
    }

    progress.at("reading the stored segments");
    let mut segments = segments.lock().unwrap().clone();
    segments.sort_by_key(|(timerange, _)| start_ns(timerange));
    let first_start = start_ns(&segments[0].0);
    let mut first_frame = 0;
    // `(source time, pair)`.
    let mut pairs = Vec::new();
    // Each segment's PCR PID in the PMT, and the PIDs with a PCR.
    let mut clocks = Vec::new();
    for (i, (timerange, ts)) in segments.iter().enumerate() {
        let pcr = pcr_pids(ts);
        report(format!(
            "{case}: segment {timerange}: longest PCR step in ms, by PID: {pcr:?}"
        ));
        clocks.push((pmt_pcr_pid(ts), pcr));
        let per_pid = pes_per_pid(ts);
        if !per_pid.contains_key(&VIDEO_PID) || !per_pid.contains_key(&AUDIO_PID) {
            report(format!("{case}: segment {timerange} has only {per_pid:?}"));
            continue;
        }
        let path = dir.path().join(format!("segment{i}.ts"));
        std::fs::write(&path, ts).unwrap();
        let mut heard = decode(&path);
        let found = heard.pairs();
        report_timeline(&case, timerange, ts, &heard);
        let start = heard.frames.first().expect("video in the segment").0;
        if i == 0 {
            first_frame = start;
        }
        for pair in found {
            let at = start_ns(timerange) - first_start + pair.at - start;
            report(format!(
                "{case}: segment {timerange}, source {:.0} ms: beep {:.1} ms after the flash \
                 (by timestamp {:.1}), file {:.1}",
                ms(at),
                ms(pair.counted),
                ms(pair.stamped),
                ms(file_offset)
            ));
            pairs.push((at, pair));
        }
    }
    report(format!(
        "{case}: first stored frame at {:.1} ms in its segment",
        ms(first_frame)
    ));

    // Something was measured before, between and after the gaps.
    let edges = [
        0,
        frame_ns(GAPS[0].end) as i64,
        frame_ns(GAPS[1].end) as i64,
        frame_ns(FRAMES) as i64,
    ];
    for part in edges.windows(2) {
        assert!(
            pairs.iter().any(|(at, _)| (part[0]..part[1]).contains(at)),
            "{case}: no flash measured between {:.0} and {:.0} ms",
            ms(part[0]),
            ms(part[1])
        );
    }
    let off: Vec<String> = pairs
        .iter()
        .filter(|(_, p)| (p.counted - file_offset).abs() > TOLERANCE_NS)
        .map(|(at, p)| {
            format!(
                "at {:.0} ms: {:.1} ms (by timestamp {:.1})",
                ms(*at),
                ms(p.counted),
                ms(p.stamped)
            )
        })
        .collect();
    // The stored timeline against the file's, both as the PES headers have it.
    let Some(base) = pes_timestamps(&source_ts)
        .iter()
        .find(|p| p.0 == VIDEO_PID)
        .map(|p| p.1)
    else {
        panic!("{case}: no video in the source file");
    };
    let Some(stored_base) = segments
        .iter()
        .flat_map(|(_, ts)| pes_timestamps(ts))
        .find(|p| p.0 == VIDEO_PID)
        .map(|p| p.1)
    else {
        panic!("{case}: no video stored");
    };
    let stored_ts: Vec<&[u8]> = segments.iter().map(|(_, ts)| &ts[..]).collect();
    let mut faults = video_timeline_faults(
        &pes_times([source_ts.as_slice()], VIDEO_PID, base),
        &pes_times(stored_ts.iter().copied(), VIDEO_PID, stored_base),
    );
    // With the other faults, so that one failing run shows them all.
    if !off.is_empty() {
        faults.push(format!(
            "the file has its beep {:.1} ms after the flash, the stored segments: {off:?}",
            ms(file_offset)
        ));
    }
    let sound = pes_times(stored_ts, AUDIO_PID, stored_base);
    let uneven_sound: Vec<(f64, f64)> = sound
        .windows(2)
        .filter(|w| (w[1] - w[0] - samples_ns(1024) as i64).abs() > TOLERANCE_NS)
        .take(8)
        .map(|w| (ms(w[0]), ms(w[1])))
        .collect();
    if !uneven_sound.is_empty() {
        faults.push(format!(
            "stored sound repeats or skips between (ms) {uneven_sound:?}"
        ));
    }
    // A flash starts on each whole second of the file.
    let second: i64 = 1_000_000_000;
    let moved: Vec<f64> = pairs
        .iter()
        .filter(|(at, _)| (at - (at + second / 2) / second * second).abs() > TOLERANCE_NS)
        .map(|(at, _)| ms(*at))
        .collect();
    if !moved.is_empty() {
        faults.push(format!("flashes not on a whole second, at (ms) {moved:?}"));
    }
    assert!(
        faults.is_empty(),
        "{case}: the stored timeline is not the file's:\n  {}",
        faults.join("\n  ")
    );
    // `mpegtsmux` also writes PCRs in the video and audio packets, with their
    // holes; a reader takes the clock from the PID the PMT names.
    assert!(
        clocks.iter().all(|(named, pcr)| {
            *named == Some(PCR_PID) && pcr.get(&PCR_PID).is_some_and(|&step| step <= 100)
        }),
        "{case}: the PMT does not name a PCR PID of its own with a steady clock: {clocks:?}"
    );
    // Its first PCR: left on PID 0, a segment of a few frames does not decode.
    assert!(
        clocks.iter().all(|(_, pcr)| !pcr.contains_key(&0)),
        "{case}: a PCR is on PID 0: {clocks:?}"
    );
    runtime.shutdown_background();
}

fn check(offline: bool, gaps: &'static [Range<u64>], pcr_on_video: bool) {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    run_bounded(move |progress| import(progress, offline, gaps, pcr_on_video));
}

#[test]
fn a_real_time_import_keeps_the_offset_after_missing_video_frames() {
    check(false, &GAPS, false);
}

#[test]
fn an_offline_import_keeps_the_offset_after_missing_video_frames() {
    check(true, &GAPS, false);
}

#[test]
fn a_real_time_import_keeps_the_offset_of_a_whole_file() {
    check(false, &[], false);
}

#[test]
fn an_offline_import_keeps_the_offset_of_a_whole_file() {
    check(true, &[], false);
}

#[test]
fn a_real_time_import_keeps_the_timeline_of_a_file_with_its_pcr_on_the_video() {
    check(false, &GAPS, true);
}

#[test]
fn an_offline_import_keeps_the_timeline_of_a_file_with_its_pcr_on_the_video() {
    check(true, &GAPS, true);
}
