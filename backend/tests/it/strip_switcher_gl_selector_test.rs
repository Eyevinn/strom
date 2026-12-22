//! Strip Switcher (#1388, #1601): the program and preview selectors carry GL
//! memory on the GPU backend, without the QoS lock hang.
//!
//! `docs/UPSTREAM_NOTES.md` (Switching) records a lock cycle in GStreamer's
//! `input-selector`: a QoS event coming back from the muxer needs the lock the
//! selector holds while it pushes downstream. An earlier layout with the
//! selectors on GPU memory hit it, and the block keeps its selectors in system
//! memory since (ADR-019). The block's workaround is a leaky queue behind each
//! selector. This test keeps that topology and changes only the memory type the
//! selectors carry: the real `strip_switcher` block as it is built, `backend` =
//! `gpu`, with each input uploaded in front of its tee (GL memory in the bus
//! queues too, #1625) and, behind each selector's leaky queue, `glcolorscale` then `gldownload`.
//!
//! The rig: four live video sources (GRAY8, one grey level per input, with a
//! frame counter painted as eight black or white cells, offset per input) and
//! four live audio sources into the block, `buses` = 2, `strip_sets` = 2, `audio`
//! on. Program goes through `x264enc` (with B-frames), `h264parse` and, with AAC
//! audio, into `mpegtsmux` and a clock-synced `fakesink` with QoS on. Upstream
//! QoS events are sent into the muxer's sink and into the preview's tap
//! every few milliseconds, as the SRT output path's sink does per buffer. 100
//! rounds cut program and preview together, through the live path the PATCH
//! route uses (`set_program`): 100 cuts each on program and preview, 200 in all.
//!
//! Asserted:
//! * No hang. Every cut call returns, and the first frame of the new input
//!   arrives, within a bound. On a timeout the test fails without setting the
//!   pipeline to Null: a stuck streaming thread would block that state change
//!   and stall the whole `it` binary. The pipeline is leaked instead.
//! * No blended or stale frame. Each frame decodes to one input and a clean
//!   counter; after the first frame of the new input no frame of another input
//!   follows; counters of one input never go back. The first frame of an input
//!   that was hidden passed the input's gate at or after the cut was asked for
//!   (a probe behind the gate records when; the time the source made the frame
//!   also holds how late a loaded runner was in bringing it to the gate, #1631).
//!   The first frame of an input that was already shown may be a few frames old.
//! * Video spacing unchanged. The program's and preview's timestamps step by one
//!   frame interval (`videorate` makes the grid) and the output never pauses for
//!   a second.
//! * Each output shows at least half the frames that the time of the cut rounds
//!   holds at 25 fps. A round ends when the new input's first frame arrives, so
//!   the number of frames follows how long the run took (#1631).
//! * The selectors really carry GL memory: the caps on their source pads have
//!   the `memory:GLMemory` feature.
//!
//! A control test runs the same rig around the block with `backend` = `cpu`
//! (selectors in system memory): if that shows no frames the rig is at fault, not GL. When a
//! run shows no frame, the failure names the stage where the frames stop: a
//! counting probe (a diagnostic only, it never changes a buffer) sits on the
//! source pad of each element on the program's and preview's path, and the
//! message lists the buffers, caps and peer of each, and the elements that are
//! not in Playing.
//!
//! The Linux CI job runs this on Mesa software GL (`STROM_REQUIRE_GL`), the macOS
//! job on native GL, where the cycle was seen. "No hang" is evidence for the cuts
//! (100 each on program and preview, 200 in all), timing and platforms it ran
//! on, not proof: the cycle depends on timing.
//! No NVIDIA CUDA-to-GL interop is covered here.
//!
//! The code under test writes no video timestamps (`videorate` does, and is part
//! of the block as it is), so the encoder's B-frames only load the path behind it.

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::strip_switcher::{
    set_program, StripSwitcherBuilder, ACTIVE_INPUT_PROPERTY,
};
use strom::blocks::{BlockBuildContext, BlockBuildError, BlockBuildResult, BlockBuilder};
use strom_types::PropertyValue as PV;

const GL_ELEMENTS: &[&str] = &[
    "glvideomixerelement",
    "glupload",
    "glcolorconvert",
    "gldownload",
    "glcolorscale",
];

/// Beyond core GStreamer and the GL elements: the encoder and muxer of the
/// downstream, which the Linux image and Homebrew both carry (gst-plugins-ugly
/// and gst-libav).
const REQUIRED: &[&str] = &[
    "x264enc",
    "h264parse",
    "avenc_aac",
    "aacparse",
    "mpegtsmux",
    "audiotestsrc",
    "audioconvert",
    "videoconvert",
    "capsfilter",
    "fakesink",
    "appsrc",
    "appsink",
    "queue",
    "tee",
];

const INPUTS: usize = 4;
const STRIP_INPUTS: usize = 2;
const SETS: usize = 2;
const ROUNDS: usize = 100;

const W: usize = 320;
const H: usize = 180;
/// Width of one bit cell of the counter, in pixels.
const CELL: usize = W / 8;
/// One grey level per input. A GRAY8 frame that goes through GL colour
/// conversion and a limited-range YUV step shifts by up to about 16.
const LEVELS: [i32; INPUTS] = [30, 96, 166, 236];
const LEVEL_TOLERANCE: i32 = 22;
/// Pixels, in the lower half, that must all show one input's level.
const ID_POINTS: [(usize, usize); 4] = [(20, 110), (300, 110), (20, 170), (300, 170)];

/// 25 fps, the block's default rate.
const FRAME: Duration = Duration::from_millis(40);
/// Timestamp steps of the outputs may differ from a frame by this much.
const STEP_TOLERANCE_NS: i64 = 2_000_000;
/// Frames before the spacing is checked.
const WARMUP_FRAMES: u64 = 10;

/// First frames on all outputs: software GL, the context and the encoder start.
const STARTUP: Duration = Duration::from_secs(60);
/// A cut call (it takes the selector's lock) must return within this.
const CUT_CALL: Duration = Duration::from_secs(10);
/// After the cut returned, the first frame of the new input.
const FIRST_FRAME: Duration = Duration::from_secs(10);
const NULL_STATE: Duration = Duration::from_secs(15);
/// The longest the program or preview may pause between two frames.
const MAX_GAP: Duration = Duration::from_secs(1);

fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "{}", line);
}

fn props() -> HashMap<String, PV> {
    [
        ("num_inputs", PV::UInt(INPUTS as u64)),
        ("strip_inputs", PV::UInt(STRIP_INPUTS as u64)),
        ("strip_sets", PV::UInt(SETS as u64)),
        ("buses", PV::UInt(2)),
        ("audio", PV::Bool(true)),
        ("program", PV::UInt(0)),
        ("preview", PV::UInt(1)),
        ("tile_width", PV::UInt(64)),
        ("tile_height", PV::UInt(36)),
        ("pgm_resolution", PV::String(format!("{}x{}", W, H))),
        ("backend", PV::String("gpu".to_string())),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

fn build(backend: &str) -> Result<BlockBuildResult, BlockBuildError> {
    let ctx = BlockBuildContext::new(vec![], "all".into());
    let mut p = props();
    p.insert("backend".to_string(), PV::String(backend.to_string()));
    StripSwitcherBuilder.build("t", &p, &ctx)
}

fn ids(r: &BlockBuildResult) -> Vec<String> {
    r.elements.iter().map(|(i, _)| i.clone()).collect()
}

fn linked(r: &BlockBuildResult, from: &str, to: &str) -> bool {
    let is = |a: &str, b: &str| a == from && b == to;
    r.internal_links
        .iter()
        .any(|(a, b)| is(&a.element_id, &b.element_id))
}

/// The GPU backend puts GL in front of and behind the selectors, scales on GL
/// before the download, and keeps the leaky queues; the CPU backend has none of
/// it. Builds only, runs no pipeline.
#[test]
#[serial_test::serial(gl)]
fn the_gpu_backend_carries_gl_memory_on_the_selectors_and_scales_before_the_download() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    let default = build("cpu").expect("the cpu block builds");
    let gl = build("gpu").expect("the gpu block builds");
    let (default_ids, gl_ids) = (ids(&default), ids(&gl));
    // Two buses: per bus a scaler, its capsfilter and a download. The uploads
    // are per input, not per bus (#1625).
    let bus_gl = |ids: &[String]| {
        ids.iter()
            .filter(|i| {
                ["_up_", "_cc_", "_glscale", "_glfit", "_gldownload"]
                    .iter()
                    .any(|m| i.contains(m))
                    && (i.contains(":pgm_") || i.contains(":prv_"))
            })
            .count()
    };
    assert_eq!(bus_gl(&default_ids), 0);
    assert_eq!(bus_gl(&gl_ids), 2 * 3);
    // The leaky queues, selectors and the rest of the CPU block are all there.
    for id in &default_ids {
        if id.contains(":pgm_") || id.contains(":prv_") || id.contains("selector") {
            assert!(gl_ids.contains(id), "{} is not in the gpu block", id);
        }
    }
    for i in 0..INPUTS {
        let up = format!("t:upload_{}", i);
        assert!(gl_ids.contains(&up), "{} is not in the gpu block", up);
        assert!(!default_ids.contains(&up), "{} is in the default", up);
    }
    // Per bus: input queue -> selector, and the leaky queue behind the
    // selector, then the download.
    for (bus, sel) in [("pgm", "t:selector"), ("prv", "t:selector_prv")] {
        let q = format!("{}_q", sel);
        let download = format!("t:{}_gldownload", bus);
        let convert = format!("t:{}_convert", bus);
        assert!(linked(&gl, sel, &q));
        let scale = format!("t:{}_glscale", bus);
        let fit = format!("t:{}_glfit", bus);
        // Scaled on GL, behind the leaky queue and before the download.
        assert!(linked(&gl, &q, &scale));
        assert!(linked(&gl, &scale, &fit));
        assert!(linked(&gl, &fit, &download));
        assert!(linked(&gl, &download, &convert));
        assert!(!linked(&gl, &q, &download));
        assert!(!linked(&default, &q, &scale));
        let fit_caps = gl
            .elements
            .iter()
            .find(|(id, _)| *id == fit)
            .map(|(_, e)| e.property::<gst::Caps>("caps"))
            .expect("the fit capsfilter");
        assert!(fit_caps.to_string().contains("memory:GLMemory"));
        let queue = format!("t:{}_queue_0", bus);
        assert!(linked(&gl, &queue, sel));
        assert!(linked(&default, &queue, sel));
    }
}

/// Frames per input whose gate pass is recorded: ten minutes at 25 fps.
const GATE_SLOTS: usize = 15_000;

/// When each frame of one input passed the input's gate, by the frame counter,
/// which the source writes into the buffer's offset. A slot holds the
/// nanoseconds since `epoch`, 0 for a frame that has not passed.
struct GatePasses {
    epoch: Instant,
    at: Vec<AtomicU64>,
}

impl GatePasses {
    /// Watch the src pad of the block's `input_<i>`. The gate is a probe on that
    /// element's sink pad, so only buffers the gate let through get here.
    fn watch(pad: &gst::Pad) -> Arc<Self> {
        let passes = Arc::new(GatePasses {
            epoch: Instant::now(),
            at: (0..GATE_SLOTS).map(|_| AtomicU64::new(0)).collect(),
        });
        let p = passes.clone();
        // A BUFFER probe of the test only: the time of a gate pass can be seen
        // nowhere else. Per buffer: the clock and one atomic store.
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer() {
                let slot = usize::try_from(buffer.offset())
                    .ok()
                    .and_then(|counter| p.at.get(counter));
                if let Some(slot) = slot {
                    let ns = p.epoch.elapsed().as_nanos() as u64;
                    slot.store(ns.max(1), Ordering::SeqCst);
                }
            }
            gst::PadProbeReturn::Ok
        });
        passes
    }

    /// When the frame with `counter` passed the gate, if it did.
    fn passed(&self, counter: u64) -> Option<Instant> {
        let slot = self.at.get(usize::try_from(counter).ok()?)?;
        match slot.load(Ordering::SeqCst) {
            0 => None,
            ns => Some(self.epoch + Duration::from_nanos(ns)),
        }
    }
}

struct Source {
    made: Arc<Mutex<Vec<Instant>>>,
    gate: Arc<GatePasses>,
}

fn pad_of(pipeline: &gst::Pipeline, id: &str, pad: &str) -> gst::Pad {
    let element = pipeline
        .by_name(id)
        .unwrap_or_else(|| panic!("no element {}", id));
    element
        .static_pad(pad)
        .or_else(|| element.request_pad_simple(pad))
        .unwrap_or_else(|| panic!("no pad {}.{}", id, pad))
}

/// The frame of `input` with `counter`: the input's grey level, and in the upper
/// half the counter, offset by 64 per input so that two inputs never carry the
/// same bits, as eight cells of 0 or 255.
fn paint(input: usize, counter: u64) -> Vec<u8> {
    let mut f = vec![LEVELS[input] as u8; W * H];
    let encoded = (counter + 64 * input as u64) % 256;
    for bit in 0..8 {
        let v = if (encoded >> bit) & 1 == 1 { 255 } else { 0 };
        let (from, to) = (bit * CELL, (bit + 1) * CELL);
        for y in 0..H / 2 {
            let row = y * W;
            f[row + from..row + to].fill(v);
        }
    }
    f
}

#[derive(Clone, Debug)]
enum Decoded {
    Frame { input: usize, residue: u64 },
    Bad(String),
}

fn bit_of(v: i32) -> Option<u64> {
    if v <= 70 {
        Some(0)
    } else if v >= 185 {
        Some(1)
    } else {
        None
    }
}

/// Which input a frame is of and its counter modulo 256, or why it is not one
/// clean frame of one input.
fn decode(map: &[u8], stride: usize) -> Decoded {
    if stride < W || map.len() < stride * H {
        let why = format!("frame of {} bytes, stride {}", map.len(), stride);
        return Decoded::Bad(why);
    }
    let px = |x: usize, y: usize| map[y * stride + x] as i32;
    let mut seen = Vec::new();
    for (x, y) in ID_POINTS {
        let v = px(x, y);
        let near = |l: &i32| (v - l).abs() <= LEVEL_TOLERANCE;
        let Some(i) = LEVELS.iter().position(near) else {
            let why = format!("level {} at ({}, {}) is no input's", v, x, y);
            return Decoded::Bad(why);
        };
        seen.push(i);
    }
    if seen.windows(2).any(|w| w[0] != w[1]) {
        let why = format!("the levels of two inputs in one frame: {:?}", seen);
        return Decoded::Bad(why);
    }
    let input = seen[0];
    let mut encoded = 0u64;
    for bit in 0..8 {
        let x = bit * CELL + CELL / 2;
        let (upper, lower) = (bit_of(px(x, 20)), bit_of(px(x, 70)));
        match (upper, lower) {
            (Some(a), Some(b)) if a == b => encoded |= a << bit,
            _ => {
                let why = format!("cell {} of input {}: {:?} {:?}", bit, input, upper, lower);
                return Decoded::Bad(why);
            }
        }
    }
    let residue = (encoded + 256 - 64 * input as u64) % 256;
    Decoded::Frame { input, residue }
}

fn decode_sample(info: &gstreamer_video::VideoInfo, data: &[u8]) -> Decoded {
    let size = (info.width() as usize, info.height() as usize);
    if size != (W, H) {
        let why = format!("frame size {:?}", size);
        return Decoded::Bad(why);
    }
    decode(data, info.stride()[0] as usize)
}

struct Frame {
    at: Instant,
    pts: Option<gst::ClockTime>,
    decoded: Decoded,
}

type Tap = (mpsc::Receiver<Frame>, gst::glib::WeakRef<gst::Pad>);

/// A tap on `from`: `videoconvert` to GRAY8 and an appsink that decodes each
/// frame. Also returns the converter's sink pad, where a test can send an
/// upstream event into the chain behind `from`.
fn tap_from(pipeline: &gst::Pipeline, from: &gst::Pad) -> Tap {
    let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
    let gray = gst::Caps::builder("video/x-raw")
        .field("format", "GRAY8")
        .build();
    let caps = gst::ElementFactory::make("capsfilter")
        .property("caps", gray)
        .build()
        .unwrap();
    let sink = gst_app::AppSink::builder().sync(false).build();
    // Not `async`: `videorate` holds the first frame until the next one.
    sink.set_property("async", false);
    pipeline
        .add_many([&convert, &caps, sink.upcast_ref()])
        .unwrap();
    gst::Element::link_many([&convert, &caps, sink.upcast_ref()]).unwrap();
    let convert_sink = convert.static_pad("sink").unwrap();
    from.link(&convert_sink).unwrap();
    let (tx, rx) = mpsc::channel();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let (Some(buf), Some(caps)) = (sample.buffer(), sample.caps()) else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let info = gstreamer_video::VideoInfo::from_caps(caps)
                    .map_err(|_| gst::FlowError::Error)?;
                let map = buf.map_readable().map_err(|_| gst::FlowError::Error)?;
                let decoded = decode_sample(&info, map.as_slice());
                let _ = tx.send(Frame {
                    at: Instant::now(),
                    pts: buf.pts(),
                    decoded,
                });
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    (rx, convert_sink.downgrade())
}

fn terminate(pipeline: &gst::Pipeline, from: &str) {
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .unwrap();
    pipeline.add(&sink).unwrap();
    let sink_pad = sink.static_pad("sink").unwrap();
    pad_of(pipeline, from, "src").link(&sink_pad).unwrap();
}

fn make(factory: &str) -> gst::Element {
    gst::ElementFactory::make(factory)
        .build()
        .unwrap_or_else(|e| panic!("{}: {}", factory, e))
}

/// Program on to an encoder, a muxer and a clock-synced sink with QoS on, as the
/// SRT output sends it. Returns the tap of the program's video and the pad the
/// sink's QoS events enter.
fn downstream(pipeline: &gst::Pipeline) -> Tap {
    let tee = make("tee");
    let q_tap = make("queue");
    let q_enc = make("queue");
    let convert = make("videoconvert");
    let enc = gst::ElementFactory::make("x264enc")
        .property("key-int-max", 25u32)
        .property("bframes", 2u32)
        .property("b-adapt", false)
        .property("rc-lookahead", 5i32)
        .property("bitrate", 1000u32)
        .property_from_str("speed-preset", "superfast")
        .build()
        .expect("x264enc");
    let parse = make("h264parse");
    let mux = make("mpegtsmux");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", true)
        .property("qos", true)
        .property("async", false)
        .build()
        .unwrap();
    let a_convert = make("audioconvert");
    let a_enc = make("avenc_aac");
    let a_parse = make("aacparse");
    let all = [
        &tee, &q_tap, &q_enc, &convert, &enc, &parse, &mux, &sink, &a_convert, &a_enc, &a_parse,
    ];
    pipeline.add_many(all).unwrap();
    let tee_sink = tee.static_pad("sink").unwrap();
    let pgm_src = pad_of(pipeline, "t:pgm_caps", "src");
    pgm_src.link(&tee_sink).unwrap();
    gst::Element::link_many([&tee, &q_tap]).unwrap();
    gst::Element::link_many([&tee, &q_enc, &convert, &enc, &parse, &mux, &sink]).unwrap();
    let (rx, _) = tap_from(pipeline, &q_tap.static_pad("src").unwrap());
    let a_sink = a_convert.static_pad("sink").unwrap();
    let audio_src = pad_of(pipeline, "t:audio_pgm_out", "src");
    audio_src.link(&a_sink).unwrap();
    gst::Element::link_many([&a_convert, &a_enc, &a_parse, &mux]).unwrap();
    (rx, sink.static_pad("sink").unwrap().downgrade())
}

/// Sends upstream QoS events into each pad every few milliseconds until `stop`,
/// as a clock-synced sink does per late buffer. Holds the pads weakly.
fn start_qos(
    pads: Vec<gst::glib::WeakRef<gst::Pad>>,
    stop: Arc<AtomicBool>,
    sent: Arc<AtomicUsize>,
    accepted: Arc<AtomicUsize>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            for weak in &pads {
                let Some(pad) = weak.upgrade() else { return };
                // The timestamp is a running time long past, as the event of a sink
                // that found an old buffer late. A timestamp of "now" would make
                // every element with QoS on (videoconvert) drop each live frame as
                // late: its earliest time would lie ahead of the frame.
                let event = gst::event::Qos::new(
                    gst::QOSType::Underflow,
                    1.5,
                    1_000_000,
                    gst::ClockTime::ZERO,
                );
                sent.fetch_add(1, Ordering::SeqCst);
                if pad.push_event(event) {
                    accepted.fetch_add(1, Ordering::SeqCst);
                }
            }
            std::thread::sleep(Duration::from_millis(3));
        }
    })
}

fn start_video_source(
    pipeline: &gst::Pipeline,
    input: usize,
    stop: Arc<AtomicBool>,
    go: Arc<AtomicBool>,
) -> (Source, std::thread::JoinHandle<()>) {
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "GRAY8")
        .field("width", W as i32)
        .field("height", H as i32)
        .field("framerate", gst::Fraction::new(25, 1))
        .build();
    let src = gst_app::AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .do_timestamp(true)
        .caps(&caps)
        .build();
    pipeline.add(&src).unwrap();
    let queue_sink = pad_of(pipeline, &format!("t:queue_{}", input), "sink");
    src.static_pad("src").unwrap().link(&queue_sink).unwrap();
    let gate = GatePasses::watch(&pad_of(pipeline, &format!("t:input_{}", input), "src"));
    let made: Arc<Mutex<Vec<Instant>>> = Arc::default();
    let m = made.clone();
    // The thread holds the appsrc weakly: it must not keep the pipeline alive.
    let weak = src.downgrade();
    let handle = std::thread::spawn(move || {
        // An appsrc refuses buffers until the pipeline has left NULL.
        while !go.load(Ordering::SeqCst) && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let start = Instant::now();
        let mut counter = 0u64;
        while !stop.load(Ordering::SeqCst) {
            let due = start + FRAME * counter as u32;
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let Some(src) = weak.upgrade() else { return };
            let mut buffer = gst::Buffer::from_slice(paint(input, counter));
            // The key of the gate passes (see `GatePasses`).
            buffer.get_mut().expect("a new buffer").set_offset(counter);
            // Recorded before the push: the frame is made no later than this.
            m.lock().unwrap().push(Instant::now());
            if src.push_buffer(buffer).is_err() {
                return;
            }
            counter += 1;
        }
    });
    (Source { made, gate }, handle)
}

fn start_audio_source(pipeline: &gst::Pipeline, input: usize) {
    let freq = 220.0 * (input + 1) as f64;
    let src = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .property("samplesperbuffer", 1024i32)
        .property("freq", freq)
        .build()
        .expect("audiotestsrc");
    pipeline.add(&src).unwrap();
    let queue_sink = pad_of(pipeline, &format!("t:audio_queue_{}", input), "sink");
    src.static_pad("src").unwrap().link(&queue_sink).unwrap();
}

/// The counter of the latest frame of this source made with `residue` (the
/// counter modulo 256), and when it was made. `None` when none was made yet.
fn made_with(src: &Source, residue: u64) -> Option<(u64, Instant)> {
    let made = src.made.lock().unwrap();
    let mut c = (made.len() as u64).checked_sub(1)?;
    loop {
        if c % 256 == residue {
            return Some((c, made[c as usize]));
        }
        c = c.checked_sub(1)?;
    }
}

/// What the first frame of the new input is held to.
#[derive(Clone, Copy)]
enum FirstFrame {
    /// The input was shown before the cut, so frames of it were in flight: the
    /// frame may have been made this long before the cut was asked for.
    MadeWithin(Duration),
    /// The input was hidden: the frame passed its gate at or after the moment
    /// the cut was asked for.
    GatedAfterAsk,
}

/// What one output (program or preview) must show, and what it has shown.
struct Check {
    name: &'static str,
    rx: mpsc::Receiver<Frame>,
    old: usize,
    target: usize,
    seen_new: bool,
    asked: Instant,
    /// The bound on the first frame of the new input of this cut.
    first: FirstFrame,
    /// Cuts to a hidden input whose first frame passed the gate after the ask.
    gate_checked: u64,
    /// Of those, the ones made more than a frame period before the ask: the
    /// runner was late in bringing the frame to the gate.
    late_to_gate: u64,
    /// When `set_program` returned for this cut: the selector had switched.
    switched: Option<Instant>,
    last: Option<(usize, u64)>,
    last_pts: Option<gst::ClockTime>,
    last_at: Option<Instant>,
    frames: u64,
    max_gap: Duration,
}

impl Check {
    fn new(name: &'static str, rx: mpsc::Receiver<Frame>, input: usize) -> Self {
        Check {
            name,
            rx,
            old: input,
            target: input,
            seen_new: true,
            asked: Instant::now(),
            first: FirstFrame::MadeWithin(Duration::ZERO),
            gate_checked: 0,
            late_to_gate: 0,
            switched: None,
            last: None,
            last_pts: None,
            last_at: None,
            frames: 0,
            max_gap: Duration::ZERO,
        }
    }

    fn arm(&mut self, target: usize, asked: Instant, first: FirstFrame) {
        self.old = self.target;
        self.target = target;
        self.seen_new = false;
        self.asked = asked;
        self.first = first;
        self.switched = None;
    }

    /// The spacing of the output: one frame interval between timestamps, and no
    /// long pause.
    fn check_spacing(&mut self, f: &Frame) -> Result<(), String> {
        let frame_ns = FRAME.as_nanos() as i64;
        if let (Some(prev), Some(pts)) = (self.last_pts, f.pts) {
            let step = pts.nseconds() as i64 - prev.nseconds() as i64;
            let off = (step - frame_ns).abs() > STEP_TOLERANCE_NS;
            if self.frames > WARMUP_FRAMES && off {
                return Err(format!(
                    "{}: video spacing changed: a timestamp step of {} ns, a frame is {} ns",
                    self.name, step, frame_ns
                ));
            }
        }
        if f.pts.is_some() {
            self.last_pts = f.pts;
        }
        if let Some(prev) = self.last_at {
            if self.frames > WARMUP_FRAMES {
                let gap = f.at.saturating_duration_since(prev);
                self.max_gap = self.max_gap.max(gap);
            }
        }
        self.last_at = Some(f.at);
        Ok(())
    }

    /// The first frame of the new input is not a stale one.
    fn check_first_frame(
        &mut self,
        source: &Source,
        input: usize,
        counter: u64,
        made: Instant,
        f: &Frame,
    ) -> Result<(), String> {
        let asked = self.asked;
        // Times after the cut was asked for, to tell a frame that was queued
        // ahead of the gate from one that came after the switch.
        let after_ask = |t: Instant| t.saturating_duration_since(asked);
        let made_before = asked.saturating_duration_since(made);
        let why = match self.first {
            FirstFrame::MadeWithin(slack) => {
                if made + slack >= asked {
                    return Ok(());
                }
                format!(
                    "was made {:?} before the cut was asked for (allowed {:?})",
                    made_before, slack
                )
            }
            FirstFrame::GatedAfterAsk => match source.gate.passed(counter) {
                Some(passed) if passed >= asked => {
                    self.gate_checked += 1;
                    if made_before > FRAME {
                        self.late_to_gate += 1;
                        say(&format!(
                            "strip switcher GL selectors: {}: runner lag, not a stale frame: \
                             input {} counter {} was made {:?} before the cut was asked for \
                             and passed the gate {:?} after it",
                            self.name,
                            input,
                            counter,
                            made_before,
                            after_ask(passed)
                        ));
                    }
                    return Ok(());
                }
                Some(passed) => format!(
                    "passed the gate {:?} before the cut was asked for, while the input was \
                     hidden (made {:?} before it)",
                    asked.saturating_duration_since(passed),
                    made_before
                ),
                None => format!(
                    "was never seen passing the gate (made {:?} before the cut was asked for)",
                    made_before
                ),
            },
        };
        Err(format!(
            "{}: stale frame: the first frame of input {} (counter {}, pts {:?}) {}; the \
             selector had switched {:?} after the cut was asked for; the frame reached the tap \
             {:?} after it",
            self.name,
            input,
            counter,
            f.pts,
            why,
            self.switched.map(after_ask),
            after_ask(f.at)
        ))
    }

    fn feed(&mut self, f: Frame, sources: &[Source]) -> Result<(), String> {
        let name = self.name;
        let (input, residue) = match f.decoded {
            Decoded::Frame { input, residue } => (input, residue),
            Decoded::Bad(why) => return Err(format!("{}: {}", name, why)),
        };
        self.frames += 1;
        self.check_spacing(&f)?;
        let Some((counter, made)) = made_with(&sources[input], residue) else {
            return Err(format!("{}: a frame of input {} nobody made", name, input));
        };
        if self.seen_new {
            if input != self.target {
                return Err(format!(
                    "{}: stale frame: input {} after the first frame of input {} (cut from {})",
                    name, input, self.target, self.old
                ));
            }
        } else if input == self.target {
            self.seen_new = true;
            self.check_first_frame(&sources[input], input, counter, made, &f)?;
        } else if input != self.old {
            return Err(format!(
                "{}: a frame of input {}, neither the old {} nor the new {}",
                name, input, self.old, self.target
            ));
        }
        if let Some((last_input, last_counter)) = self.last {
            if last_input == input && counter < last_counter {
                return Err(format!(
                    "{}: frames of input {} out of order: counter {} after {}",
                    name, input, counter, last_counter
                ));
            }
        }
        self.last = Some((input, counter));
        Ok(())
    }
}

/// Feed every frame that arrives to its check until `deadline` or until `done`.
/// `Ok(true)` when `done` held.
fn pump(
    checks: &mut [Check],
    sources: &[Source],
    deadline: Instant,
    done: fn(&[Check]) -> bool,
) -> Result<bool, String> {
    loop {
        if done(checks) {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        let mut got = false;
        for c in checks.iter_mut() {
            while let Ok(f) = c.rx.try_recv() {
                c.feed(f, sources)?;
                got = true;
            }
        }
        if !got {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn never(_: &[Check]) -> bool {
    false
}

fn started(checks: &[Check]) -> bool {
    checks.iter().all(|c| c.frames >= 10)
}

fn all_seen_new(checks: &[Check]) -> bool {
    checks.iter().all(|c| c.seen_new)
}

/// A call that may hang, running on a thread of its own.
struct Pending<T> {
    what: String,
    rx: mpsc::Receiver<T>,
}

fn spawn_bounded<T: Send + 'static>(
    what: String,
    f: impl FnOnce() -> T + Send + 'static,
) -> Pending<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("strip-switcher-spike".to_string())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .expect("spawn");
    Pending { what, rx }
}

impl<T> Pending<T> {
    /// The result, or a failure that says what hung. The pipeline is left as it
    /// is: `Rig` leaks it on a panic and never sets it to Null.
    fn wait(self, limit: Duration) -> T {
        match self.rx.recv_timeout(limit) {
            Ok(v) => v,
            Err(_) => panic!(
                "HANG: {} did not return within {:?}. The pipeline is left running and is not \
                 set to Null (that would wait on the stuck streaming thread).",
                self.what, limit
            ),
        }
    }
}

/// Owns the pipeline. Dropped on a panic it leaks the pipeline: dropping one
/// that is not in Null warns, and setting it to Null waits on a streaming thread
/// that may be the one that hung. The threads of the rig are told to stop.
struct Rig {
    pipeline: Option<gst::Pipeline>,
    stop: Arc<AtomicBool>,
}

impl Rig {
    fn pipeline(&self) -> &gst::Pipeline {
        self.pipeline.as_ref().expect("pipeline")
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(p) = self.pipeline.take() {
            if std::thread::panicking() {
                std::mem::forget(p);
            }
        }
    }
}

fn carries_gl_memory(pad: &gst::Pad) -> bool {
    let Some(caps) = pad.current_caps() else {
        return false;
    };
    let Some(features) = caps.features(0) else {
        return false;
    };
    features.contains("memory:GLMemory")
}

/// Errors on the bus, for a failure message.
fn bus_errors(pipeline: &gst::Pipeline) -> Vec<String> {
    let bus = pipeline.bus().unwrap();
    let mut messages = Vec::new();
    while let Some(m) = bus.pop() {
        if let gst::MessageView::Error(e) = m.view() {
            let from = m.src().map(|s| s.path_string());
            messages.push(format!("{:?}: {} ({:?})", from, e.error(), e.debug()));
        }
    }
    messages
}

/// A pad on the path of one frame through the block, with a count of the
/// buffers that crossed it.
///
/// The probe is a diagnostic of this test and nothing else: it counts, never
/// changes or drops a buffer, and exists so that a run that shows no frame can
/// say at which element they stop (the CI log of the first run only said "no
/// frames").
struct Stage {
    name: String,
    pad: gst::glib::WeakRef<gst::Pad>,
    count: Arc<AtomicUsize>,
}

/// Counting probes along the program's and the preview's path from the input
/// that is on air at the start (input 0 for program, input 1 for preview) to the
/// output. An element the block does not have is left out. In order, so that
/// the first stage with no buffers is where the frames stop.
fn count_stages(pipeline: &gst::Pipeline) -> Vec<Stage> {
    let mut stages = Vec::new();
    let paths: [(&str, usize, &str, &str); 2] = [
        ("pgm", 0, "selector", "pgm"),
        ("prv", 1, "selector_prv", "prv"),
    ];
    for (bus, input, selector, prefix) in paths {
        let path = [
            format!("t:queue_{}", input),
            format!("t:input_{}", input),
            format!("t:videoconvert_{}", input),
            format!("t:upload_{}", input),
            format!("t:glconvert_{}", input),
            format!("t:glcaps_{}", input),
            format!("t:{}_queue_{}", bus, input),
            format!("t:{}", selector),
            format!("t:{}_q", selector),
            format!("t:{}_gldownload", prefix),
            format!("t:{}_convert", prefix),
            format!("t:{}_scale", prefix),
            format!("t:{}_rate", prefix),
            format!("t:{}_caps", prefix),
        ];
        for id in path {
            let Some(pad) = pipeline.by_name(&id).and_then(|e| e.static_pad("src")) else {
                continue;
            };
            let count = Arc::new(AtomicUsize::new(0));
            let c = count.clone();
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                c.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
            stages.push(Stage {
                name: id,
                pad: pad.downgrade(),
                count,
            });
        }
    }
    stages
}

fn state_name(s: gst::State) -> String {
    format!("{:?}", s)
}

/// Why no frame arrived, as far as the pipeline shows: its state, the elements
/// that are not in Playing, and for each stage the buffers that crossed it, its
/// caps and its peer. The first stage of a path with no buffers, behind one that
/// had some, is named.
fn diagnose(pipeline: &gst::Pipeline, stages: &[Stage]) -> String {
    let mut out = String::new();
    let (result, current, pending) = pipeline.state(gst::ClockTime::ZERO);
    out.push_str(&format!(
        "pipeline: {:?}, {} (pending {})\n",
        result,
        state_name(current),
        state_name(pending)
    ));
    for e in pipeline.iterate_elements().into_iter().flatten() {
        let (r, cur, pend) = e.state(gst::ClockTime::ZERO);
        if cur != gst::State::Playing {
            out.push_str(&format!(
                "  not Playing: {}: {:?}, {} (pending {})\n",
                e.name(),
                r,
                state_name(cur),
                state_name(pend)
            ));
        }
    }
    let mut previous: Option<(&str, usize)> = None;
    let mut first_dry = Vec::new();
    for s in stages {
        if s.name.starts_with("t:queue_") {
            previous = None;
        }
        let n = s.count.load(Ordering::Relaxed);
        let (caps, peer) = match s.pad.upgrade() {
            Some(p) => (
                p.current_caps()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "no caps".to_string()),
                p.peer()
                    .and_then(|q| q.parent_element())
                    .map(|e| e.name().to_string())
                    .unwrap_or_else(|| "not linked".to_string()),
            ),
            None => ("pad gone".to_string(), String::new()),
        };
        out.push_str(&format!(
            "  {}.src: {} buffers, caps: {}, linked to: {}\n",
            s.name, n, caps, peer
        ));
        match previous {
            Some((before, m)) if m > 0 && n == 0 => first_dry.push(format!(
                "{} passed {} buffers, {} passed none",
                before, m, s.name
            )),
            None if n == 0 => first_dry.push(format!(
                "{} passed none, the first stage of its path",
                s.name
            )),
            _ => {}
        }
        previous = Some((s.name.as_str(), n));
    }
    if first_dry.is_empty() {
        out.push_str("  no stage stops the flow: every stage passed buffers\n");
    } else {
        for line in first_dry {
            out.push_str(&format!("  frames stop where: {}\n", line));
        }
    }
    out
}

/// Everything a run needs, after the pipeline is Playing.
struct Started {
    rig: Rig,
    stop: Arc<AtomicBool>,
    sources: Vec<Source>,
    threads: Vec<std::thread::JoinHandle<()>>,
    sent: Arc<AtomicUsize>,
    accepted: Arc<AtomicUsize>,
    checks: [Check; 2],
    stages: Vec<Stage>,
}

/// Builds the block on `backend`, puts the rig around it (sources, program
/// downstream, preview tap, QoS) and sets the pipeline to Playing.
fn start(backend: &str) -> Started {
    let built = build(backend).expect("the block builds");
    let pipeline = gst::Pipeline::new();
    for (_, e) in &built.elements {
        pipeline.add(e).unwrap();
    }
    for (from, to) in &built.internal_links {
        let f = pad_of(
            &pipeline,
            &from.element_id,
            from.pad_name.as_deref().unwrap(),
        );
        let t = pad_of(&pipeline, &to.element_id, to.pad_name.as_deref().unwrap());
        f.link(&t)
            .unwrap_or_else(|e| panic!("{:?} -> {:?}: {:?}", from, to, e));
    }
    drop(built);

    // Program: tap, encoder, muxer, clock-synced sink. Preview: tap. The strip and
    // the preview's audio end in sinks.
    let (pgm_rx, mux_sink_pad) = downstream(&pipeline);
    let (prv_rx, prv_tap_pad) = tap_from(&pipeline, &pad_of(&pipeline, "t:prv_caps", "src"));
    terminate(&pipeline, "t:strip_caps");
    terminate(&pipeline, "t:audio_prv_out");
    let stages = count_stages(&pipeline);

    let stop = Arc::new(AtomicBool::new(false));
    let go = Arc::new(AtomicBool::new(false));
    let rig = Rig {
        pipeline: Some(pipeline),
        stop: stop.clone(),
    };
    let mut sources = Vec::new();
    let mut threads = Vec::new();
    for i in 0..INPUTS {
        let (s, h) = start_video_source(rig.pipeline(), i, stop.clone(), go.clone());
        sources.push(s);
        threads.push(h);
        start_audio_source(rig.pipeline(), i);
    }
    let sent = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::new(AtomicUsize::new(0));
    let qos_pads = vec![mux_sink_pad, prv_tap_pad];
    let qos = start_qos(qos_pads, stop.clone(), sent.clone(), accepted.clone());
    threads.push(qos);

    rig.pipeline().set_state(gst::State::Playing).unwrap();
    go.store(true, Ordering::SeqCst);

    let checks = [
        Check::new("program", pgm_rx, 0),
        Check::new("preview", prv_rx, 1),
    ];
    Started {
        rig,
        stop,
        sources,
        threads,
        sent,
        accepted,
        checks,
        stages,
    }
}

/// Waits for frames on both outputs. Without them the test fails naming where
/// the frames stop (see [`diagnose`]), and the bus errors.
fn await_frames(s: &mut Started, what: &str) {
    let deadline = Instant::now() + STARTUP;
    let up = pump(&mut s.checks, &s.sources, deadline, started).unwrap_or_else(|e| panic!("{}", e));
    if !up {
        panic!(
            "{}: no frames on the outputs within {:?} (program {}, preview {}); bus errors: \
             {:#?}\n{}",
            what,
            STARTUP,
            s.checks[0].frames,
            s.checks[1].frames,
            bus_errors(s.rig.pipeline()),
            diagnose(s.rig.pipeline(), &s.stages)
        );
    }
}

/// The control: the same rig around the `cpu` backend (selectors in system
/// memory). It must show frames on both outputs. If it
/// does not, the rig is at fault and a failure of the GPU block says nothing about
/// GL; if it does, a failure of the GPU block is the GL selectors'.
#[test]
#[serial_test::serial(gl)]
fn the_rig_shows_frames_around_the_block_as_it_is() {
    if !common::gl_available(GL_ELEMENTS) || !common::plugins_available(REQUIRED) {
        return;
    }
    let mut s = start("cpu");
    await_frames(&mut s, "control (selectors in system memory)");
    s.stop.store(true, Ordering::SeqCst);
    for h in s.threads.drain(..) {
        h.join().unwrap();
    }
    let weak = s.rig.pipeline().downgrade();
    let to_null = spawn_bounded("set_state(Null)".to_string(), move || {
        weak.upgrade().map(|p| p.set_state(gst::State::Null))
    });
    to_null.wait(NULL_STATE);
    s.rig.pipeline = None;
    say(&format!(
        "strip switcher GL selectors, control: {} program and {} preview frames",
        s.checks[0].frames, s.checks[1].frames
    ));
}

/// Program and preview, 100 cuts each, with the selectors on GL memory.
#[test]
#[serial_test::serial(gl)]
fn program_and_preview_cut_100_times_with_gl_selectors_under_qos() {
    if !common::gl_available(GL_ELEMENTS) || !common::plugins_available(REQUIRED) {
        return;
    }
    let mut s = start("gpu");
    // Frames on both outputs, and proof that the selectors carry GL memory.
    await_frames(&mut s, "GL selectors");
    let Started {
        mut rig,
        stop,
        sources,
        threads,
        sent,
        accepted,
        mut checks,
        stages: _,
    } = s;
    for id in ["t:selector", "t:selector_prv"] {
        let pad = pad_of(rig.pipeline(), id, "src");
        let caps = pad.current_caps();
        assert!(carries_gl_memory(&pad), "{} carries {:?}", id, caps);
    }
    // Scaled before the download: the download takes GL memory at program size.
    for id in ["t:pgm_gldownload", "t:prv_gldownload"] {
        let pad = pad_of(rig.pipeline(), id, "sink");
        let caps = pad.current_caps().expect("negotiated");
        assert!(carries_gl_memory(&pad), "{} takes {:?}", id, caps);
        let st = caps.structure(0).unwrap();
        assert_eq!(st.get::<i32>("width").unwrap() as usize, W, "{}", id);
        assert_eq!(st.get::<i32>("height").unwrap() as usize, H, "{}", id);
    }

    let pgm_sel = rig.pipeline().by_name("t:selector").unwrap().downgrade();
    let prv_sel = rig
        .pipeline()
        .by_name("t:selector_prv")
        .unwrap()
        .downgrade();
    let (mut program, mut preview) = (0usize, 1usize);
    let mut cuts = 0usize;
    // The window of the frame-count floor: the rounds and the tail.
    let run_start = Instant::now();
    let frames_before = [checks[0].frames, checks[1].frames];
    for n in 0..ROUNDS {
        // Settle while the frames of the last cut flow: vary the phase of the
        // cut against the frames.
        let settle = Instant::now() + Duration::from_millis(60 + (n as u64 * 13) % 50);
        if let Err(e) = pump(&mut checks, &sources, settle, never) {
            panic!("round {} (settling): {}", n, e);
        }
        let new_program = (program + 1 + (n / 2) % 3) % INPUTS;
        let new_preview = (preview + 1 + (n / 3) % 3) % INPUTS;
        // An input is shown when it is on a bus or a tile of set 0. A hidden
        // input's gate is shut, so the first frame of one passes the gate after
        // the cut was asked for. It may have been made well before: the gate
        // drops a frame when the frame reaches it, and on a loaded runner
        // (software GL, two cuts at once) the thread of the input's queue may
        // run late (#1631). One that was shown may have frames in flight.
        let shown = |i: usize| i == program || i == preview || i / STRIP_INPUTS == 0;
        let first = |i: usize| {
            if shown(i) {
                FirstFrame::MadeWithin(FRAME * 5)
            } else {
                FirstFrame::GatedAfterAsk
            }
        };
        let asked = Instant::now();
        checks[0].arm(new_program, asked, first(new_program));
        checks[1].arm(new_preview, asked, first(new_preview));
        // Both cuts at once, each on a thread of its own, so that a hang in the
        // selector's lock is a timeout here and not a stuck test.
        let p = spawn_bounded(format!("round {} program cut", n), {
            let weak = pgm_sel.clone();
            move || {
                let sel = weak.upgrade()?;
                let r = set_program(&sel, ACTIVE_INPUT_PROPERTY, &PV::UInt(new_program as u64))?;
                Some((r, Instant::now()))
            }
        });
        let v = spawn_bounded(format!("round {} preview cut", n), {
            let weak = prv_sel.clone();
            move || {
                let sel = weak.upgrade()?;
                let r = set_program(&sel, ACTIVE_INPUT_PROPERTY, &PV::UInt(new_preview as u64))?;
                Some((r, Instant::now()))
            }
        });
        let Some((pgm_result, pgm_done)) = p.wait(CUT_CALL) else {
            panic!("round {}: program cut: the selector is gone", n);
        };
        let Some((prv_result, prv_done)) = v.wait(CUT_CALL) else {
            panic!("round {}: preview cut: the selector is gone", n);
        };
        assert_eq!(pgm_result, Ok(()), "round {}: program cut", n);
        assert_eq!(prv_result, Ok(()), "round {}: preview cut", n);
        checks[0].switched = Some(pgm_done);
        checks[1].switched = Some(prv_done);
        cuts += 2;
        program = new_program;
        preview = new_preview;
        let deadline = Instant::now() + FIRST_FRAME;
        match pump(&mut checks, &sources, deadline, all_seen_new) {
            Err(e) => panic!("round {}: {}", n, e),
            Ok(true) => {}
            Ok(false) => {
                let waiting: Vec<&str> = checks
                    .iter()
                    .filter(|c| !c.seen_new)
                    .map(|c| c.name)
                    .collect();
                panic!(
                    "HANG: round {}: the cuts returned, but no frame of the new input reached {} \
                     within {:?} (program to {}, preview to {}). The pipeline is left running \
                     and is not set to Null.",
                    n,
                    waiting.join(" and "),
                    FIRST_FRAME,
                    new_program,
                    new_preview
                );
            }
        }
    }
    // The tail of the last cut.
    let tail = Instant::now() + Duration::from_millis(300);
    if let Err(e) = pump(&mut checks, &sources, tail, never) {
        panic!("after the last cut: {}", e);
    }
    let elapsed = run_start.elapsed();

    stop.store(true, Ordering::SeqCst);
    for h in threads {
        h.join().unwrap();
    }
    let weak = rig.pipeline().downgrade();
    let to_null = spawn_bounded("set_state(Null)".to_string(), move || {
        weak.upgrade().map(|p| p.set_state(gst::State::Null))
    });
    to_null.wait(NULL_STATE);
    rig.pipeline = None;

    let sent = sent.load(Ordering::SeqCst);
    let accepted = accepted.load(Ordering::SeqCst);
    say(&format!(
        "strip switcher GL selectors: {} cuts, {} QoS events sent ({} accepted)",
        cuts, sent, accepted
    ));
    for c in &checks {
        say(&format!(
            "strip switcher GL selectors: {}: {} frames, longest gap {:?}",
            c.name, c.frames, c.max_gap
        ));
        say(&format!(
            "strip switcher GL selectors: {}: {} cuts to a hidden input gated after the ask, \
             {} of them late to the gate",
            c.name, c.gate_checked, c.late_to_gate
        ));
    }
    assert_eq!(cuts, 2 * ROUNDS);
    assert!(sent >= 200, "only {} QoS events were sent", sent);
    // Or the check of the gate pass never ran.
    let gate_checked: u64 = checks.iter().map(|c| c.gate_checked).sum();
    assert!(gate_checked > 0, "no cut went to a hidden input");
    // Both outputs run at 25 fps (one frame per `FRAME`). Require half the frames
    // the measured time holds. Not a fixed count: a round ends when the new
    // input's first frame arrives, so faster cuts make a shorter run with fewer
    // frames (#1631). Program frames and longest gap over the whole test in seven
    // CI jobs: 423/227 ms and 396/168 ms before #1630; 301/86, 324/104, 338/149,
    // 349/144 and 297/83 ms with it (the last failed a floor of 300).
    let frame_periods = (elapsed.as_nanos() / FRAME.as_nanos()) as u64;
    let floor = frame_periods / 2;
    for (c, before) in checks.iter().zip(frames_before) {
        let frames = c.frames - before;
        say(&format!(
            "strip switcher GL selectors: {}: {} frames in {:?} of cuts ({} frame periods), \
             floor {}",
            c.name, frames, elapsed, frame_periods, floor
        ));
        assert!(
            frames >= floor,
            "{}: {} frames in {:?}, the floor is {}",
            c.name,
            frames,
            elapsed,
            floor
        );
        assert!(c.max_gap < MAX_GAP, "{} paused for {:?}", c.name, c.max_gap);
    }
}
