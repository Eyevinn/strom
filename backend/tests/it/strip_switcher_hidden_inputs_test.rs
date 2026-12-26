//! Strip Switcher: an input that nothing shows is not processed (#1383).
//!
//! The block is built as the flow builds it (`StripSwitcherBuilder`), four live
//! sources feed it, and the cuts go through the live path the PATCH route uses
//! (`set_program`), with `buses` = 2 and `strip_sets` = 2. The sources stamp
//! each frame with its input and a counter in the grey level, and the test
//! records when each frame was made, so the frame seen on an output after a
//! cut can be traced to the moment it was produced.
//!
//! * Criterion 1: no buffer of a hidden input reaches `input_<i>` (where a GPU
//!   host downloads or uploads it), yet its caps reach `videoconvert_<i>`
//!   (`upload_<i>` on the GPU backend).
//! * Criterion 4: after each cut to an input that was hidden, the first frame
//!   of the new input on the output was made after the cut was asked for. An
//!   input that was already shown has frames in flight, so one made just
//!   before the cut may legitimately reach the output (#1485).
//! * Criterion 5: a cut to a hidden input takes no longer than a cut to a
//!   shown one, plus an allowance, compared over the same run: one frame
//!   interval on the CPU backend; on the GPU backend two, three on macOS
//!   (see the comment at the assertion).
//!
//! The same run is made with `backend` = `gpu` (`..._on_the_gpu_backend`, which
//! needs the GL elements and runs on software GL in CI, see
//! `common::gl_available`). The program and preview paths are the same elements
//! on both backends. The strip's pixels go through GL colour conversion, so on
//! the GPU backend the strip is checked by which set it shows (the grey level
//! of set 0 against that of set 1) and not by frame, and the strip's cuts leave
//! the latency comparison out.
//!
//! The CPU run uses plain CPU elements only (`appsrc`, `appsink`,
//! `input-selector`, `compositor`, `videoconvert`, `videoscale`, `videorate`).

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::strip_switcher::{
    set_program, Settings, StripSwitcherBuilder, ACTIVE_INPUT_PROPERTY, STRIP_SET_PROPERTY,
};
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom_types::PropertyValue as PV;

const INPUTS: usize = 4;
const STRIP_INPUTS: usize = 2;
const SETS: usize = 2;
/// 25 fps, the block's default rate.
const FRAME: Duration = Duration::from_millis(40);
/// Counters per input in the grey level; 8 frames is 320 ms, far above the
/// latency of the block.
const CYCLE: u64 = 8;

/// The grey level of the frame `counter` of `input`: 32 steps of 8, which a
/// round trip through limited-range YUV keeps apart.
fn level(input: usize, counter: u64) -> u8 {
    4 + 8 * (input as u8 * CYCLE as u8 + (counter % CYCLE) as u8)
}

/// `(input, counter mod CYCLE)` of a grey level, or `None` for black (no frame
/// of an input yet).
fn decode(v: u8) -> Option<(usize, u64)> {
    if v < 2 {
        return None;
    }
    let idx = (v as i32 / 8).clamp(0, (INPUTS as i32 * CYCLE as i32) - 1) as u64;
    Some(((idx / CYCLE) as usize, idx % CYCLE))
}

/// When each frame of one input was made, by counter.
type Made = Arc<Mutex<Vec<Instant>>>;

/// Which set a strip tile's grey level belongs to, for a backend whose colour
/// path shifts the level: set 0 shows input 0 (levels 4 to 60), set 1 shows
/// input 2 (levels 132 to 188). Black (no frame yet) is `None`.
fn decode_set(v: u8) -> Option<usize> {
    if v < 2 {
        return None;
    }
    Some(usize::from(v >= 96))
}

const GL_ELEMENTS: &[&str] = &[
    "glvideomixerelement",
    "glupload",
    "glcolorconvert",
    "gldownload",
    "glcolorscale",
];

fn props(backend: Option<&str>) -> HashMap<String, PV> {
    let mut p: HashMap<String, PV> = [
        ("num_inputs", PV::UInt(INPUTS as u64)),
        ("strip_inputs", PV::UInt(STRIP_INPUTS as u64)),
        ("strip_sets", PV::UInt(SETS as u64)),
        ("buses", PV::UInt(2)),
        ("program", PV::UInt(0)),
        ("preview", PV::UInt(1)),
        ("tile_width", PV::UInt(64)),
        ("tile_height", PV::UInt(36)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    if let Some(backend) = backend {
        p.insert("backend".to_string(), PV::String(backend.to_string()));
    }
    p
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

/// An output of the block on to an appsink reading grey frames; each frame's
/// centre pixel (or, for the strip, the centre of tile 0) is sent with the time
/// it was seen.
fn tap(
    pipeline: &gst::Pipeline,
    from: &str,
    point: Option<(usize, usize)>,
) -> mpsc::Receiver<(Instant, u8)> {
    let convert = gst::ElementFactory::make("videoconvert").build().unwrap();
    let caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::builder("video/x-raw")
                .field("format", "GRAY8")
                .build(),
        )
        .build()
        .unwrap();
    let sink = gst_app::AppSink::builder().sync(false).build();
    // Not `async`: the sink does not hold the pipeline in PAUSED until it has
    // a buffer. `videorate` keeps the first frame until the next one arrives,
    // and live sources send nothing while the pipeline is PAUSED, so a sink
    // that waits for its preroll buffer waits for ever.
    sink.set_property("async", false);
    pipeline
        .add_many([&convert, &caps, sink.upcast_ref()])
        .unwrap();
    gst::Element::link_many([&convert, &caps, sink.upcast_ref()]).unwrap();
    pad_of(pipeline, from, "src")
        .link(&convert.static_pad("sink").unwrap())
        .unwrap();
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
                let stride = info.stride()[0] as usize;
                let (x, y) =
                    point.unwrap_or((info.width() as usize / 2, info.height() as usize / 2));
                if let Some(v) = map.get(y * stride + x) {
                    let _ = tx.send((Instant::now(), *v));
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    rx
}

struct Source {
    made: Made,
}

fn start_source(
    pipeline: &gst::Pipeline,
    input: usize,
    stop: Arc<AtomicBool>,
    go: Arc<AtomicBool>,
) -> (Source, std::thread::JoinHandle<()>) {
    let src = gst_app::AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .do_timestamp(true)
        .caps(
            &gst::Caps::builder("video/x-raw")
                .field("format", "GRAY8")
                .field("width", 64i32)
                .field("height", 36i32)
                .field("framerate", gst::Fraction::new(25, 1))
                .build(),
        )
        .build();
    pipeline.add(&src).unwrap();
    src.static_pad("src")
        .unwrap()
        .link(&pad_of(pipeline, &format!("t:queue_{}", input), "sink"))
        .unwrap();
    let made: Made = Arc::new(Mutex::new(Vec::new()));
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
            let buffer = gst::Buffer::from_slice(vec![level(input, counter); 64 * 36]);
            // Recorded before the push: the frame is made no later than this.
            m.lock().unwrap().push(Instant::now());
            if src.push_buffer(buffer).is_err() {
                return;
            }
            counter += 1;
        }
    });
    (Source { made }, handle)
}

/// Where a frame seen `(input, residue)` was made: the latest counter of that
/// input with that residue.
fn made_at(src: &Source, residue: u64) -> Instant {
    let made = src.made.lock().unwrap();
    let mut c = made.len() as u64 - 1;
    while c % CYCLE != residue {
        c -= 1;
    }
    made[c as usize]
}

#[derive(Clone, Copy, Debug)]
enum Cut {
    Program(usize),
    Preview(usize),
    StripSet(usize),
}

/// What is shown, for the test's own bookkeeping.
#[derive(Clone, Copy)]
struct Shown {
    program: usize,
    preview: usize,
    set: usize,
}

impl Shown {
    fn shows(&self, i: usize) -> bool {
        i == self.program || i == self.preview || i / STRIP_INPUTS == self.set
    }
    fn apply(&mut self, cut: Cut) {
        match cut {
            Cut::Program(i) => self.program = i,
            Cut::Preview(i) => self.preview = i,
            Cut::StripSet(s) => self.set = s,
        }
    }
}

/// A test that panics leaves its pipeline running, and dropping the last
/// reference to a running pipeline ends the whole test binary in a crash. On a
/// panic this keeps one reference for ever and tells the sources to stop. It
/// does not set the pipeline to Null, which would wait on a streaming thread
/// that may be the one that hung.
struct LeakOnPanic {
    pipeline: gst::Pipeline,
    stop: Arc<AtomicBool>,
}

impl Drop for LeakOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.stop.store(true, Ordering::SeqCst);
            std::mem::forget(self.pipeline.clone());
        }
    }
}

fn median(v: &mut [Duration]) -> Duration {
    v.sort();
    v[v.len() / 2]
}

// `serial(gl)` is the GPU twin's key: the CPU run creates no GL context, but its
// cut latencies are compared against a one-frame allowance, so the two runs do
// not share the runner (#1485).
#[test]
#[serial_test::serial(gl)]
fn a_hidden_input_is_not_processed_and_a_cut_to_it_is_as_fast() {
    run(Some("cpu"));
}

/// The same run with the strip composed on the GPU (`backend` = `gpu`). Fails
/// if the GPU chain does not build, does not link or negotiate, drops the
/// input gate, or breaks a cut.
#[test]
#[serial_test::serial(gl)]
fn a_hidden_input_is_not_processed_and_a_cut_to_it_is_as_fast_on_the_gpu_backend() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    run(Some("gpu"));
}

fn run(backend: Option<&str>) {
    gst::init().unwrap();
    let gpu = backend == Some("gpu");
    let pipeline = gst::Pipeline::new();
    let properties = props(backend);
    let built = StripSwitcherBuilder
        .build(
            "t",
            &properties,
            &BlockBuildContext::new(vec![], "all".into()),
        )
        .unwrap();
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
    let layout = Settings::parse(&properties).layout().unwrap();
    let tile0 = &layout.tiles[0];
    let pgm = tap(&pipeline, "t:pgm_caps", None);
    let prv = tap(&pipeline, "t:prv_caps", None);
    let strip = tap(
        &pipeline,
        "t:strip_caps",
        Some((
            (tile0.x + tile0.width / 2) as usize,
            (tile0.y + tile0.height / 2) as usize,
        )),
    );

    // Count what reaches `input_<i>`'s source pad: the buffers that a GPU host
    // would download.
    let reached: Vec<Arc<AtomicUsize>> = (0..INPUTS).map(|_| Arc::default()).collect();
    for (i, counter) in reached.iter().enumerate() {
        let counter = counter.clone();
        pad_of(&pipeline, &format!("t:input_{}", i), "src").add_probe(
            gst::PadProbeType::BUFFER,
            move |_, _| {
                counter.fetch_add(1, Ordering::SeqCst);
                gst::PadProbeReturn::Ok
            },
        );
    }

    let stop = Arc::new(AtomicBool::new(false));
    let go = Arc::new(AtomicBool::new(false));
    // Declared after `pipeline`, so dropped before it.
    let _leak = LeakOnPanic {
        pipeline: pipeline.clone(),
        stop: stop.clone(),
    };
    let mut sources = Vec::new();
    let mut threads = Vec::new();
    for i in 0..INPUTS {
        let (s, h) = start_source(&pipeline, i, stop.clone(), go.clone());
        sources.push(s);
        threads.push(h);
    }
    pipeline.set_state(gst::State::Playing).unwrap();
    go.store(true, Ordering::SeqCst);

    // Wait for the shown inputs to reach the outputs.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = (false, false, false);
    while Instant::now() < deadline && !(seen.0 && seen.1 && seen.2) {
        seen.0 |= pgm
            .try_iter()
            .any(|(_, v)| decode(v).map(|d| d.0) == Some(0));
        seen.1 |= prv
            .try_iter()
            .any(|(_, v)| decode(v).map(|d| d.0) == Some(1));
        seen.2 |= strip.try_iter().any(|(_, v)| {
            if gpu {
                decode_set(v) == Some(0)
            } else {
                decode(v).map(|d| d.0) == Some(0)
            }
        });
        std::thread::sleep(Duration::from_millis(20));
    }
    if !(seen.0 && seen.1 && seen.2) {
        // Say why: the pipeline state, what reached each input and what the
        // bus reported.
        let bus = pipeline.bus().unwrap();
        let mut messages = Vec::new();
        while let Some(m) = bus.pop() {
            match m.view() {
                gst::MessageView::Error(e) => messages.push(format!(
                    "error from {:?}: {} ({:?})",
                    m.src().map(|s| s.path_string()),
                    e.error(),
                    e.debug()
                )),
                gst::MessageView::Warning(w) => messages.push(format!(
                    "warning from {:?}: {} ({:?})",
                    m.src().map(|s| s.path_string()),
                    w.error(),
                    w.debug()
                )),
                _ => {}
            }
        }
        let reached_now: Vec<usize> = reached.iter().map(|c| c.load(Ordering::SeqCst)).collect();
        let made: Vec<usize> = sources
            .iter()
            .map(|s| s.made.lock().unwrap().len())
            .collect();
        panic!(
            "no frames on the outputs: {:?}; state {:?} (result, current, pending); made per input {:?}; reached input_i {:?}; bus: {:#?}",
            seen,
            pipeline.state(gst::ClockTime::ZERO),
            made,
            reached_now,
            messages
        );
    }

    // Criterion 1. Inputs 2 and 3 are hidden (program 0, preview 1, set 0):
    // nothing of theirs reaches the input element, but their caps reach the
    // converter, so a caps change on a hidden input is handled as before.
    std::thread::sleep(Duration::from_millis(400));
    assert!(reached[0].load(Ordering::SeqCst) > 5, "shown input 0 flows");
    assert!(reached[1].load(Ordering::SeqCst) > 5, "shown input 1 flows");
    for (i, count) in reached.iter().enumerate().skip(2) {
        assert_eq!(
            count.load(Ordering::SeqCst),
            0,
            "a buffer of hidden input {} reached input_{}",
            i,
            i
        );
        let front = if gpu { "upload" } else { "videoconvert" };
        let convert = pad_of(&pipeline, &format!("t:{}_{}", front, i), "sink");
        assert!(
            convert.current_caps().is_some(),
            "the caps of hidden input {} did not pass",
            i
        );
    }

    // Criteria 4 and 5: cuts through the live path.
    let pgm_sel = pipeline.by_name("t:selector").unwrap();
    let prv_sel = pipeline.by_name("t:selector_prv").unwrap();
    let mixer = pipeline.by_name("t:strip_mixer").unwrap();
    let cuts = [
        Cut::Program(2),
        Cut::Preview(3),
        Cut::Program(1),
        Cut::StripSet(1),
        Cut::Preview(0),
        Cut::Program(3),
        Cut::StripSet(0),
        Cut::Program(0),
        Cut::Preview(2),
        Cut::StripSet(1),
        Cut::Program(2),
        Cut::Preview(1),
        Cut::StripSet(0),
        Cut::Program(1),
        Cut::Preview(3),
        Cut::Program(0),
        Cut::StripSet(1),
        Cut::Preview(0),
        Cut::Program(3),
        Cut::StripSet(0),
        Cut::Preview(2),
        Cut::Program(1),
        Cut::Program(2),
        Cut::Preview(1),
        Cut::Program(0),
        Cut::StripSet(1),
        Cut::Preview(3),
        Cut::Program(1),
        Cut::StripSet(0),
        Cut::Preview(0),
    ];
    let mut shown = Shown {
        program: 0,
        preview: 1,
        set: 0,
    };
    let (mut to_hidden, mut to_shown) = (Vec::new(), Vec::new());
    for (n, cut) in cuts.iter().enumerate() {
        // Vary the phase of the cut against the frames.
        std::thread::sleep(Duration::from_millis(150 + (n as u64 * 13) % 40));
        let (rx, input) = match *cut {
            Cut::Program(i) => (&pgm, i),
            Cut::Preview(i) => (&prv, i),
            Cut::StripSet(s) => (&strip, s * STRIP_INPUTS),
        };
        let was_hidden = !shown.shows(input);
        // A strip cut on the GPU backend is checked by set, not by frame.
        let by_set = gpu && matches!(cut, Cut::StripSet(_));
        rx.try_iter().for_each(drop);
        let asked = Instant::now();
        let result = match *cut {
            Cut::Program(i) => set_program(&pgm_sel, ACTIVE_INPUT_PROPERTY, &PV::UInt(i as u64)),
            Cut::Preview(i) => set_program(&prv_sel, ACTIVE_INPUT_PROPERTY, &PV::UInt(i as u64)),
            Cut::StripSet(s) => set_program(&mixer, STRIP_SET_PROPERTY, &PV::UInt(s as u64)),
        };
        assert_eq!(result, Some(Ok(())), "cut {} {:?}", n, cut);
        shown.apply(*cut);
        let applied = Instant::now();
        // The first frame of the new input on the output.
        let give_up = applied + Duration::from_secs(3);
        let (seen_at, residue) = loop {
            let left = give_up.saturating_duration_since(Instant::now());
            let (at, v) = rx
                .recv_timeout(left.max(Duration::from_millis(1)))
                .unwrap_or_else(|_| panic!("cut {} {:?}: the new input never arrived", n, cut));
            let decoded = if by_set {
                decode_set(v).map(|set| (set * STRIP_INPUTS, 0))
            } else {
                decode(v)
            };
            if let Some((i, r)) = decoded {
                if i == input {
                    break (at, r);
                }
            }
        };
        if by_set {
            continue;
        }
        let latency = seen_at.saturating_duration_since(applied);
        // Written past libtest's capture, so a passing run shows it too. The
        // CPU and GPU runs share one log, so each line names its backend.
        let _ = writeln!(
            std::io::stderr(),
            "cut latency ({}): cut {} {:?}, {} input {}: {:?}",
            if gpu { "gpu" } else { "cpu" },
            n,
            cut,
            if was_hidden { "hidden" } else { "shown" },
            input,
            latency
        );
        if was_hidden {
            let made = made_at(&sources[input], residue);
            // The source stamps a frame just before `push_buffer`, so a frame
            // stamped a few tens of microseconds before `asked` can still be
            // pushed after the cut: the stamp is not the moment it entered the
            // pipeline. That is a measurement gap (macOS CI saw 29 and 64 us),
            // not a frame the gate let through. The tolerance is an eighth of
            // a frame, far below the 40 ms age of a frame made for the
            // previous interval, which is what a frame that was processed
            // while the input was hidden would look like.
            let tolerance = FRAME / 8;
            assert!(
                made + tolerance >= asked,
                "cut {} {:?}: the first frame of input {} was made {:?} before the cut",
                n,
                cut,
                input,
                asked.saturating_duration_since(made)
            );
        }
        if was_hidden {
            to_hidden.push(latency);
        } else {
            to_shown.push(latency);
        }
    }

    stop.store(true, Ordering::SeqCst);
    for h in threads {
        h.join().unwrap();
    }
    pipeline.set_state(gst::State::Null).unwrap();

    // The strip's cuts are not timed on the GPU backend: 8 of the program and
    // preview cuts go to a hidden input.
    let min_hidden = if gpu { 5 } else { 10 };
    assert!(
        to_hidden.len() >= min_hidden && to_shown.len() >= 5,
        "cuts to hidden {} and to shown {}",
        to_hidden.len(),
        to_shown.len()
    );
    let (h, s) = (median(&mut to_hidden), median(&mut to_shown));
    let _ = writeln!(
        std::io::stderr(),
        "cut latency ({}), median: to a hidden input {:?} ({} cuts), to a shown one {:?} ({} cuts)",
        if gpu { "gpu" } else { "cpu" },
        h,
        to_hidden.len(),
        s,
        to_shown.len()
    );
    // On the GPU backend the macOS runner (virtual, software GL) takes a cut
    // to a shown input about 150 ms and one to a hidden input about 195 ms
    // (CI run 50830028421 on #1605, 43 ms apart; 100.9 ms against 37.8 ms
    // before the selectors carried GL memory, #1485). A hidden input pays its
    // first upload at the cut, and that is slow there. The allowance is three
    // frames on macOS. The other platforms get two: CI runs software GL on
    // Linux too, where a cut to a hidden input took 72.68 ms and one to a
    // shown input 32.31 ms, 0.37 ms over one frame (CI run 51637077433 on
    // 334b804b, #1742). The CPU backend keeps one frame. The check above that
    // no frame was made while the input was hidden is unchanged.
    let allowance = if gpu && cfg!(target_os = "macos") {
        FRAME * 3
    } else if gpu {
        FRAME * 2
    } else {
        FRAME
    };
    assert!(
        h <= s + allowance,
        "a cut to a hidden input took {:?}, to a shown one {:?}",
        h,
        s
    );
}
