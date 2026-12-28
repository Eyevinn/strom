//! Strip Switcher: two inputs change picture size at the same time, again and
//! again, while the other two keep theirs (#1938). No input may stop.
//!
//! The block is built as the flow builds it (`StripSwitcherBuilder`) with two
//! buses, one changing input on program and the other on preview, and four live
//! `appsrc` inputs. A new size travels with the first buffer in it, as a sample
//! with caps, which is how the replay player sends one. The run is made on the
//! GPU backend with system-memory and with GL-memory inputs, and on the CPU
//! backend.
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

use crate::common;
use crate::common::bounded::{pipeline_report, run_within, Progress};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::HashMap;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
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
/// The inputs that change size: on preview and program. 0 and 1 are the ones
/// that keep theirs.
const CHANGING: [usize; 2] = [2, 3];
const LARGE: (i32, i32) = (1920, 1080);
const SMALL: (i32, i32) = (320, 240);
const KEPT: (i32, i32) = (640, 360);
const FRAME: Duration = Duration::from_millis(40);
/// How long a size lasts before the next one.
const ROUND: Duration = Duration::from_millis(400);
/// Size changes each changing input makes at least.
const CHANGES: usize = 50;
/// Every input and output must have moved within this long.
const STALL: Duration = Duration::from_secs(5);
/// The whole run, teardown included.
const LIMIT: Duration = Duration::from_secs(180);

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
    run_within(LIMIT, |progress| scenario(progress, "gpu", Memory::System));
}

#[test]
#[serial_test::serial(gl)]
fn gl_inputs_changing_size_together_stop_no_input_on_the_gpu_backend() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    run_within(LIMIT, |progress| scenario(progress, "gpu", Memory::Gl));
}

#[test]
#[serial_test::serial(gl)]
fn inputs_changing_size_together_stop_no_input_on_the_cpu_backend() {
    gst::init().unwrap();
    if !common::plugins_available(&["compositor", "videoconvert", "videoscale", "videorate"]) {
        return;
    }
    run_within(LIMIT, |progress| scenario(progress, "cpu", Memory::System));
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

/// The block on `backend` in a pipeline, with its outputs in sinks.
fn block_pipeline(backend: &str) -> (gst::Pipeline, Vec<(String, String)>) {
    let properties: HashMap<String, PV> = [
        ("backend", PV::String(backend.to_string())),
        ("num_inputs", PV::UInt(INPUTS as u64)),
        ("strip_inputs", PV::UInt(INPUTS as u64)),
        ("buses", PV::UInt(2)),
        ("program", PV::UInt(CHANGING[0] as u64)),
        ("preview", PV::UInt(CHANGING[1] as u64)),
        ("tile_width", PV::UInt(64)),
        ("tile_height", PV::UInt(36)),
        ("pgm_resolution", PV::String("640x360".to_string())),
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

/// Push frames until `stop`. A changing input takes its size from the time
/// since `start`, so both changing inputs change at the same instant.
fn push(
    src: gst::glib::WeakRef<gst_app::AppSrc>,
    changing: bool,
    start: Instant,
    changes: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) {
    let mut sent = None;
    let mut due = start;
    while !stop.load(Ordering::SeqCst) {
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        due = (due + FRAME).max(Instant::now());
        let size = if !changing {
            KEPT
        } else if (start.elapsed().as_millis() / ROUND.as_millis()) & 1 == 0 {
            LARGE
        } else {
            SMALL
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

/// Errors, and warnings about negotiation, on the bus.
fn failures(bus: &gst::Bus) -> Vec<String> {
    let mut found = Vec::new();
    while let Some(message) = bus.pop() {
        let (kind, text) = match message.view() {
            gst::MessageView::Error(e) => (
                "error",
                format!("{} ({})", e.error(), e.debug().unwrap_or_default()),
            ),
            gst::MessageView::Warning(w) => {
                let text = format!("{} ({})", w.error(), w.debug().unwrap_or_default());
                if !text.contains("not negotiated") && !text.contains("not-negotiated") {
                    continue;
                }
                ("warning", text)
            }
            _ => continue,
        };
        let from = message.src().map(|s| s.path_string());
        found.push(format!("{} from {:?}: {}", kind, from, text));
    }
    found
}

fn report(counters: &[(String, Arc<AtomicUsize>)]) -> String {
    counters
        .iter()
        .map(|(name, c)| format!("{}={}", name, c.load(Ordering::Relaxed)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn scenario(progress: &Progress, backend: &str, memory: Memory) {
    let what = format!("{} backend, {:?} memory inputs", backend, memory);
    progress.at("build");
    let (pipeline, mixer_pads) = block_pipeline(backend);
    progress.on_timeout(pipeline_report(&pipeline));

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
    progress.at("to PLAYING");
    pipeline.set_state(gst::State::Playing).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    let mut changes = Vec::new();
    let mut threads = Vec::new();
    for (i, src) in sources.iter().enumerate() {
        let counter = Arc::new(AtomicUsize::new(0));
        let changing = CHANGING.contains(&i);
        if changing {
            changes.push(counter.clone());
        }
        let (src, stop) = (src.downgrade(), stop.clone());
        threads.push(std::thread::spawn(move || {
            push(src, changing, start, counter, stop)
        }));
    }

    progress.at("size changes");
    let bus = pipeline.bus().unwrap();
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
        panic!("{}\n{}", summary, failure);
    }
}
