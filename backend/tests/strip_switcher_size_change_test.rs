//! Strip Switcher: two inputs change picture size at the same time, again and
//! again, while the other two keep theirs (#1938). No input may stop.
//!
//! The block is built as the flow builds it (`StripSwitcherBuilder`) with two
//! buses and four live `appsrc` inputs. A new size travels with the first buffer
//! in it, as a sample with caps. The changing inputs wait for each other before
//! each new size. The run is made on the GPU backend with system-memory and with
//! GL-memory inputs, and on the CPU backend, with one changing input on program
//! and the other on preview.
//!
//! The control runs put program and preview on the two inputs that keep their
//! size, so neither bus's `glfit` gets new caps. A failure there does not come
//! from the bus scalers.
//!
//! One run makes the program the size of one of the two sizes, so that a bus
//! scaler goes into passthrough and out of it again.
//!
//! CUDA input is not covered: CI has no `cudadownload`, so the adapter named in
//! #1938's log is not in these pipelines.
//!
//! Each run prints how many RECONFIGURE events went upstream from each input's
//! tee. An input that never changes size and still counts them is being made to
//! renegotiate by what happens on another input.
//!
//! The probes are the test's own: they count buffers and events and change
//! nothing.
//!
//! When an element reports a negotiation failure, the failure message carries
//! the caps around it, what each branch behind its input allows, and its own
//! debug lines. Keeping those lines replaces GStreamer's log function and raises
//! debug thresholds for the whole process, hence the target of its own.

pub mod common;

use common::bounded::{pipeline_report, run_within, Progress};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::time::{Duration, Instant};
use strom::blocks::builtin::strip_switcher::StripSwitcherBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom_types::PropertyValue as PV;

const GL_ELEMENTS: &[&str] = &[
    "glvideomixerelement",
    "glupload",
    "glcolorconvert",
    "gldownload",
    "glcolorscale",
];

const INPUTS: usize = 4;
/// The inputs that change size. 0 and 1 are the ones that keep theirs.
const CHANGING: [usize; 2] = [2, 3];
/// The inputs on program and preview in the control runs.
const UNCHANGING: [usize; 2] = [0, 1];
const LARGE: (i32, i32) = (1920, 1080);
const SMALL: (i32, i32) = (320, 240);
const KEPT: (i32, i32) = (640, 360);
/// The program size of the runs in which no input has it on a bus that changes.
const PROGRAM: &str = "640x360";
/// The program size at which the small size passes through the bus scaler.
const SMALL_PROGRAM: &str = "320x240";
const FRAME: Duration = Duration::from_millis(40);
/// How long a size lasts before the next one.
const ROUND: Duration = Duration::from_millis(400);
/// Size changes each changing input makes at least.
const CHANGES: usize = 50;
/// Every input and output must have moved within this long.
const STALL: Duration = Duration::from_secs(5);
/// The whole run, teardown included.
const LIMIT: Duration = Duration::from_secs(180);
/// How long a changing input waits for the other before it changes alone.
const MEET_LIMIT: Duration = Duration::from_secs(1);
/// The debug categories kept for a failure message.
const DEBUG_CATEGORIES: &[&str] = &[
    "basetransform",
    "capsfilter",
    "glfilter",
    "glupload",
    "gluploadelement",
    "glcolorconvert",
    "glcolorconvertelement",
];
/// The most debug lines kept per object, and the most a failure message shows.
const DEBUG_LINES: usize = 150;

/// The last debug lines of each of the block's objects, numbered in the order
/// they were logged.
static DEBUG_LOG: Mutex<BTreeMap<String, VecDeque<(u64, String)>>> = Mutex::new(BTreeMap::new());

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Memory {
    System,
    Gl,
}

#[test]
#[serial_test::serial(gl)]
fn inputs_changing_size_together_stop_no_input_on_the_gpu_backend() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    run_within(LIMIT, |progress| {
        scenario(progress, "gpu", Memory::System, CHANGING, PROGRAM)
    });
}

#[test]
#[serial_test::serial(gl)]
fn gl_inputs_changing_size_together_stop_no_input_on_the_gpu_backend() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    run_within(LIMIT, |progress| {
        scenario(progress, "gpu", Memory::Gl, CHANGING, PROGRAM)
    });
}

#[test]
#[serial_test::serial(gl)]
fn control_inputs_off_the_buses_change_size_on_the_gpu_backend() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    run_within(LIMIT, |progress| {
        scenario(progress, "gpu", Memory::System, UNCHANGING, PROGRAM)
    });
}

#[test]
#[serial_test::serial(gl)]
fn control_gl_inputs_off_the_buses_change_size_on_the_gpu_backend() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    run_within(LIMIT, |progress| {
        scenario(progress, "gpu", Memory::Gl, UNCHANGING, PROGRAM)
    });
}

#[test]
#[serial_test::serial(gl)]
fn inputs_changing_to_and_from_the_program_size_on_the_gpu_backend() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    run_within(LIMIT, |progress| {
        scenario(progress, "gpu", Memory::System, CHANGING, SMALL_PROGRAM)
    });
}

#[test]
#[serial_test::serial(gl)]
fn inputs_changing_size_together_stop_no_input_on_the_cpu_backend() {
    gst::init().unwrap();
    if !common::plugins_available(&["compositor", "videoconvert", "videoscale", "videorate"]) {
        return;
    }
    run_within(LIMIT, |progress| {
        scenario(progress, "cpu", Memory::System, CHANGING, PROGRAM)
    });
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

/// A count of the buffers through `pad`, under `name`.
fn count(pad: &gst::Pad, name: String) -> (String, Arc<AtomicUsize>) {
    let counter = Arc::new(AtomicUsize::new(0));
    let c = counter.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        c.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    (name, counter)
}

/// The block on `backend` in a pipeline, with its outputs in sinks and the
/// inputs `buses` on program and preview, at the program size `program`.
fn block_pipeline(
    backend: &str,
    buses: [usize; 2],
    program: &str,
) -> (gst::Pipeline, Vec<(String, String)>) {
    let properties: HashMap<String, PV> = [
        ("backend", PV::String(backend.to_string())),
        ("num_inputs", PV::UInt(INPUTS as u64)),
        ("strip_inputs", PV::UInt(INPUTS as u64)),
        ("buses", PV::UInt(2)),
        ("program", PV::UInt(buses[0] as u64)),
        ("preview", PV::UInt(buses[1] as u64)),
        ("tile_width", PV::UInt(64)),
        ("tile_height", PV::UInt(36)),
        ("pgm_resolution", PV::String(program.to_string())),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let built = StripSwitcherBuilder
        .build(
            "t",
            &properties,
            &BlockBuildContext::new(vec![], "all".into()),
        )
        .expect("the block builds");
    let pipeline = gst::Pipeline::new();
    for (_, e) in &built.elements {
        pipeline.add(e).unwrap();
    }
    let mut mixer_pads = Vec::new();
    for (from, to) in &built.internal_links {
        let from_pad = from.pad_name.as_deref().unwrap();
        let to_pad = to.pad_name.as_deref().unwrap();
        pad_of(&pipeline, &from.element_id, from_pad)
            .link(&pad_of(&pipeline, &to.element_id, to_pad))
            .unwrap_or_else(|e| panic!("{:?} -> {:?}: {:?}", from, to, e));
        if to.element_id == "t:strip_mixer" {
            mixer_pads.push((from.element_id.clone(), to_pad.to_string()));
        }
    }
    for id in ["t:pgm_caps", "t:prv_caps", "t:strip_caps"] {
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add(&sink).unwrap();
        pad_of(&pipeline, id, "src")
            .link(&sink.static_pad("sink").unwrap())
            .unwrap();
    }
    (pipeline, mixer_pads)
}

/// The `appsrc` of input `i`, linked to its `queue_<i>`, through `glupload`
/// for GL memory.
fn source(pipeline: &gst::Pipeline, i: usize, memory: Memory) -> gst_app::AppSrc {
    let src = gst_app::AppSrc::builder()
        .is_live(true)
        .format(gst::Format::Time)
        .do_timestamp(true)
        .block(true)
        .build();
    pipeline.add(&src).unwrap();
    let out = match memory {
        Memory::System => src.static_pad("src").unwrap(),
        Memory::Gl => {
            let upload = gst::ElementFactory::make("glupload").build().unwrap();
            let caps = gst::ElementFactory::make("capsfilter")
                .property(
                    "caps",
                    gst::Caps::builder("video/x-raw")
                        .features(["memory:GLMemory"])
                        .build(),
                )
                .build()
                .unwrap();
            pipeline.add_many([&upload, &caps]).unwrap();
            gst::Element::link_many([src.upcast_ref::<gst::Element>(), &upload, &caps]).unwrap();
            caps.static_pad("src").unwrap()
        }
    };
    out.link(&pad_of(pipeline, &format!("t:queue_{}", i), "sink"))
        .unwrap();
    src
}

/// An NV12 frame of `size` with its caps.
fn frame(size: (i32, i32)) -> (gst::Caps, gst::Buffer) {
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "NV12")
        .field("width", size.0)
        .field("height", size.1)
        .field("framerate", gst::Fraction::new(25, 1))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    let bytes = size.0 as usize * size.1 as usize * 3 / 2;
    (caps, gst::Buffer::from_slice(vec![128u8; bytes]))
}

/// Where the changing inputs wait for each other: how many are waiting, and how
/// many times they have all met.
#[derive(Default)]
struct Meet {
    state: Mutex<(usize, u64)>,
    all: Condvar,
}

impl Meet {
    /// Return when every changing input is here, on `stop`, or after
    /// [`MEET_LIMIT`], so that a stopped input does not hold the other back.
    fn wait(&self, stop: &AtomicBool) {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        if state.0 == CHANGING.len() {
            *state = (0, state.1 + 1);
            self.all.notify_all();
            return;
        }
        let met = state.1;
        let limit = Instant::now() + MEET_LIMIT;
        while state.1 == met {
            if stop.load(Ordering::SeqCst) || Instant::now() > limit {
                state.0 -= 1;
                return;
            }
            let wait = Duration::from_millis(20);
            state = self.all.wait_timeout(state, wait).unwrap().0;
        }
    }
}

/// Push frames until `stop`. An input with `meet` changes size every [`ROUND`],
/// after meeting the other changing input.
fn push(
    src: gst::glib::WeakRef<gst_app::AppSrc>,
    meet: Option<Arc<Meet>>,
    changes: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) {
    let mut sent = None;
    let mut due = Instant::now();
    let mut change_at = due + ROUND;
    let mut large = true;
    while !stop.load(Ordering::SeqCst) {
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        if let Some(meet) = &meet {
            if Instant::now() >= change_at {
                meet.wait(&stop);
                large = !large;
                change_at = Instant::now() + ROUND;
            }
        }
        due = (due + FRAME).max(Instant::now());
        let size = match (&meet, large) {
            (None, _) => KEPT,
            (Some(_), true) => LARGE,
            (Some(_), false) => SMALL,
        };
        let (caps, buffer) = frame(size);
        let sample = gst::Sample::builder().buffer(&buffer).caps(&caps).build();
        let Some(src) = src.upgrade() else { return };
        if src.push_sample(&sample).is_err() {
            return;
        }
        if sent.is_some_and(|s| s != size) {
            changes.fetch_add(1, Ordering::SeqCst);
        }
        sent = Some(size);
    }
}

/// Keep the debug lines of the block's objects. With `GST_DEBUG` set, nothing is
/// changed. The default log function is removed so that the raised thresholds do
/// not fill the CI log.
fn capture_debug() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var_os("GST_DEBUG").is_some() {
            return;
        }
        gst::log::remove_default_log_function();
        let sequence = AtomicU64::new(0);
        // Never removed: it lasts as long as the test process.
        let _ = gst::log::add_log_function(
            move |category, level, _file, function, _line, object, message| {
                if !DEBUG_CATEGORIES.contains(&category.name()) {
                    return;
                }
                let object = object.map(|o| o.to_string()).unwrap_or_default();
                if !object.contains("t:") {
                    return;
                }
                let text = message.get().map(|m| m.to_string()).unwrap_or_default();
                let line = format!("{level:?} {} {function} {object}: {text}", category.name());
                let number = sequence.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut log) = DEBUG_LOG.lock() {
                    let lines = log.entry(object).or_default();
                    if lines.len() >= DEBUG_LINES {
                        lines.pop_front();
                    }
                    lines.push_back((number, line));
                }
            },
        );
        for name in DEBUG_CATEGORIES {
            gst::log::set_threshold_for_name(name, gst::DebugLevel::Debug);
        }
    });
}

/// The last debug lines of `element` and its pads.
fn debug_lines(element: &str) -> String {
    // A pad is `element:pad`, the element itself its name, bracketed or not.
    let (of_element, of_pad) = (format!("{}>", element), format!("{}:", element));
    let mut lines: Vec<(u64, String)> = DEBUG_LOG
        .lock()
        .unwrap()
        .iter()
        .filter(|(object, _)| {
            object.as_str() == element || object.contains(&of_element) || object.contains(&of_pad)
        })
        .flat_map(|(_, lines)| lines.iter().cloned())
        .collect();
    lines.sort_by_key(|(number, _)| *number);
    let skipped = lines.len().saturating_sub(DEBUG_LINES);
    lines
        .into_iter()
        .skip(skipped)
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn text_of(caps: Option<gst::Caps>) -> String {
    caps.map_or_else(|| "none".to_string(), |c| c.to_string())
}

/// What surrounds `element` as it reports a negotiation failure: its caps and
/// what its peer allows, what each branch behind its input's tee allows, the
/// bus scalers' filters, and its debug lines.
fn diagnose(pipeline: &gst::Pipeline, element: &str) -> String {
    let mut out = vec![format!("--- at the negotiation failure of {}", element)];
    if let Some(failing) = pipeline.by_name(element) {
        if let Some(sink) = failing.static_pad("sink") {
            out.push(format!("sink caps: {}", text_of(sink.current_caps())));
        }
        if let Some(src) = failing.static_pad("src") {
            out.push(format!("src caps: {}", text_of(src.current_caps())));
            out.push(format!("peer allows: {}", src.peer_query_caps(None)));
        }
    }
    let input = element.rsplit('_').next().unwrap_or_default();
    if let Some(tee) = pipeline.by_name(&format!("t:tee_{}", input)) {
        for pad in tee.src_pads() {
            let branch = pad.peer().and_then(|p| p.parent_element());
            out.push(format!(
                "branch {:?} allows: {}",
                branch.map(|e| e.name()),
                pad.peer_query_caps(None)
            ));
        }
    }
    for id in ["t:pgm_glfit", "t:prv_glfit"] {
        if let Some(fit) = pipeline.by_name(id) {
            let caps = fit.property::<gst::Caps>("caps");
            out.push(format!("{} filter: {}", id, caps));
        }
    }
    out.push(debug_lines(element));
    out.join("\n")
}

/// An error, or a warning about negotiation.
fn failure_of(message: &gst::Message) -> Option<String> {
    let (kind, text) = match message.view() {
        gst::MessageView::Error(e) => (
            "error",
            format!("{} ({})", e.error(), e.debug().unwrap_or_default()),
        ),
        gst::MessageView::Warning(w) => {
            let text = format!("{} ({})", w.error(), w.debug().unwrap_or_default());
            if !text.contains("not negotiated") && !text.contains("not-negotiated") {
                return None;
            }
            ("warning", text)
        }
        _ => return None,
    };
    let from = message.src().map(|s| s.path_string());
    Some(format!("{} from {:?}: {}", kind, from, text))
}

/// Errors, and warnings about negotiation, on the bus.
fn failures(bus: &gst::Bus) -> Vec<String> {
    std::iter::from_fn(|| bus.pop())
        .filter_map(|message| failure_of(&message))
        .collect()
}

fn report(counters: &[(String, Arc<AtomicUsize>)]) -> String {
    counters
        .iter()
        .map(|(name, c)| format!("{}={}", name, c.load(Ordering::Relaxed)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn scenario(progress: &Progress, backend: &str, memory: Memory, buses: [usize; 2], program: &str) {
    let what = format!(
        "{} backend, {:?} memory inputs, program and preview on {:?} at {}",
        backend, memory, buses, program
    );
    capture_debug();
    DEBUG_LOG.lock().unwrap().clear();
    progress.at("build");
    let (pipeline, mixer_pads) = block_pipeline(backend, buses, program);
    progress.on_timeout(pipeline_report(&pipeline));
    // A fallback to the CPU chain must not pass as the GPU one.
    assert_eq!(
        pipeline.by_name("t:upload_0").is_some(),
        backend == "gpu",
        "the GL chain is built on the gpu backend only"
    );

    let mut flowing = Vec::new();
    let mut reconfigures = Vec::new();
    for i in 0..INPUTS {
        let tee = format!("t:tee_{}", i);
        let sink = pad_of(&pipeline, &tee, "sink");
        flowing.push(count(&sink, tee.clone()));
        let counter = Arc::new(AtomicUsize::new(0));
        let c = counter.clone();
        sink.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
            if let Some(gst::PadProbeData::Event(event)) = &info.data {
                if event.type_() == gst::EventType::Reconfigure {
                    c.fetch_add(1, Ordering::Relaxed);
                }
            }
            gst::PadProbeReturn::Ok
        });
        reconfigures.push((tee, counter));
    }
    assert_eq!(mixer_pads.len(), INPUTS, "one strip tile per input");
    for (from, pad) in &mixer_pads {
        let tile = pad_of(&pipeline, "t:strip_mixer", pad);
        flowing.push(count(&tile, format!("strip tile from {}", from)));
    }
    for id in ["t:pgm_caps", "t:prv_caps", "t:strip_caps"] {
        flowing.push(count(&pad_of(&pipeline, id, "src"), id.to_string()));
    }

    let sources: Vec<_> = (0..INPUTS).map(|i| source(&pipeline, i, memory)).collect();
    // Taken on the thread that posts the first negotiation failure, while the
    // caps are still those it failed on.
    let diagnosis = Arc::new(Mutex::new(String::new()));
    let bus = pipeline.bus().unwrap();
    let (found, weak) = (diagnosis.clone(), pipeline.downgrade());
    let taken = AtomicBool::new(false);
    bus.set_sync_handler(move |_, message| {
        let negotiation = failure_of(message)
            .is_some_and(|f| f.contains("not negotiated") || f.contains("not-negotiated"));
        if negotiation && !taken.swap(true, Ordering::SeqCst) {
            if let (Some(pipeline), Some(source)) = (weak.upgrade(), message.src()) {
                // Not under the lock: a query could post on this thread.
                let text = diagnose(&pipeline, &source.name());
                *found.lock().unwrap() = text;
            }
        }
        gst::BusSyncReply::Pass
    });
    progress.at("to PLAYING");
    pipeline.set_state(gst::State::Playing).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    let meet = Arc::new(Meet::default());
    let mut changes = Vec::new();
    let mut threads = Vec::new();
    for (i, src) in sources.iter().enumerate() {
        let counter = Arc::new(AtomicUsize::new(0));
        let changing = CHANGING.contains(&i);
        if changing {
            changes.push(counter.clone());
        }
        let (src, stop) = (src.downgrade(), stop.clone());
        let meet = changing.then(|| meet.clone());
        threads.push(std::thread::spawn(move || push(src, meet, counter, stop)));
    }

    progress.at("size changes");
    let deadline = start + Duration::from_secs(120);
    let mut seen: Vec<usize> = vec![0; flowing.len()];
    let mut checked = Instant::now();
    // All changes were made before the window that is being watched began.
    let mut settled = false;
    let failure = loop {
        std::thread::sleep(Duration::from_millis(100));
        let errors = failures(&bus);
        if !errors.is_empty() {
            // Let the other inputs' messages arrive too.
            std::thread::sleep(Duration::from_millis(500));
            let mut all = errors;
            all.extend(failures(&bus));
            break Some(all.join("\n"));
        }
        if checked.elapsed() >= STALL {
            let stalled: Vec<_> = flowing
                .iter()
                .zip(&seen)
                .filter(|((_, c), before)| c.load(Ordering::Relaxed) == **before)
                .map(|((name, _), _)| name.clone())
                .collect();
            if !stalled.is_empty() {
                break Some(format!("no buffers for {:?} at {:?}", STALL, stalled));
            }
            seen = flowing
                .iter()
                .map(|(_, c)| c.load(Ordering::Relaxed))
                .collect();
            checked = Instant::now();
            // Ends on a full window after the last change asked for.
            if settled {
                break None;
            }
            settled = changes.iter().all(|c| c.load(Ordering::SeqCst) >= CHANGES);
        }
        if Instant::now() > deadline {
            break Some(format!("fewer than {} size changes in 120 s", CHANGES));
        }
    };

    progress.at("to NULL");
    stop.store(true, Ordering::SeqCst);
    // NULL releases a push that is blocked on a stopped input.
    pipeline.set_state(gst::State::Null).unwrap();
    for t in threads {
        t.join().unwrap();
    }

    let made: Vec<_> = changes.iter().map(|c| c.load(Ordering::SeqCst)).collect();
    let summary = format!(
        "#1938 {}: size changes {:?}; buffers: {}; RECONFIGURE upstream: {}",
        what,
        made,
        report(&flowing),
        report(&reconfigures)
    );
    // `writeln!`, not `eprintln!`: the line must reach the log of a passing run.
    let _ = writeln!(std::io::stderr(), "{}", summary);
    if let Some(failure) = failure {
        panic!("{}\n{}\n{}", summary, failure, diagnosis.lock().unwrap());
    }
}
