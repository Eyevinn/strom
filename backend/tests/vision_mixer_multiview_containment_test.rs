//! A failing element in the vision mixer's multiview must not stop the program,
//! the inputs or their recordings, and must not end the production (#1431,
//! place 2 of #1423).
//!
//! Every link into the multiview (`mv_comp` and what feeds it) goes through a
//! `StromBranchGuard` named for the mixer (`<block>:mv_guard_*`, part
//! `multiviewer`): from `tee_pgm.src_1`, from each input tee's pads, from the
//! overlay and from the border underlays (`PipelineParams::link_to_multiview`).
//! An error from an element of the multiview is then a contained failure: the
//! bus handler walks upstream, finds only such guards, latches them and posts a
//! `PipelineWarning` with `contained` set, not a `PipelineError`. Open Live ends
//! a production on a `PipelineError` from the mixer block.
//!
//! The failing element fails the way a real one does: its sink pad's chain
//! function posts an element error (`gst::element_error!`, source = the
//! element) and answers `FlowError::Error`, after `PASS_FIRST` buffers it
//! passed on. Nothing in the test finds or latches a guard, so with a guard
//! missing anywhere upstream of the failing element the walk reaches a source,
//! the error stays an error, and the test fails. The same happens with the
//! guards left out of the builders.
//!
//! Two elements fail in turn: `capsfilter_mv` behind the compositor, whose walk
//! covers every sink pad of `mv_comp`, and the last element of the program feed
//! in front of it (`capsfilter_pgm_mv` on CPU, `queue_pgm_mv` on GL).
//! The CPU mixer runs with and without PiPs (PiPs add the pip pads and the
//! border underlays), the GL mixer with PiPs.
//!
//! Hardware: CI has no CUDA or D3D; the GL tests here run on software GL and
//! stand for the GPU path, whose builder is the same call.
//!
//! Every test runs one at a time (`serial(gl)`, #1095), the CPU ones too: each
//! calls `strom::gpu::detect_gpu_capabilities`, which creates an EGL display and
//! context, and that races the GL probe of the GPU tests (#1602). The same rule
//! and its reason are in `vision_mixer_input_format_test.rs`. The GL tests skip
//! when the host cannot create a GL context, unless `STROM_REQUIRE_GL` is set.
//!
//! Own test target, because a containment that fails here can abort the process:
//! `GstVideoAggregator` asserts, and does not return an error, on a buffer that
//! reaches `mv_comp` before a segment (#1568).

pub mod common;
pub mod vision_mixer_input_format;

use vision_mixer_input_format::{elem, link, mixer_block, ready, Backend};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::{ContainedFailure, Flow, PropertyValue as PV, StromEvent};
use tokio::sync::broadcast::error::TryRecvError;

/// Fewest buffers each watched branch must receive in `WINDOW`.
const MIN_IN_WINDOW: u64 = 10;

/// Buffers the failing element passes on before it fails.
const PASS_FIRST: u64 = 5;

/// How long the program is watched after the failure was reported.
const WINDOW: Duration = Duration::from_secs(3);

/// How long a test waits for something that must happen. A cold software-GL
/// runner can take many seconds to the first frame.
const DEADLINE: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Seen {
    /// (source, text, contained) of each `PipelineWarning`.
    warnings: Vec<(String, String, Option<ContainedFailure>)>,
    errors: Vec<String>,
}

fn drain(rx: &mut tokio::sync::broadcast::Receiver<StromEvent>, seen: &mut Seen) {
    loop {
        match rx.try_recv() {
            Ok(StromEvent::PipelineWarning {
                warning,
                source,
                contained,
                ..
            }) => seen
                .warnings
                .push((source.unwrap_or_default(), warning, contained)),
            Ok(StromEvent::PipelineError { error, source, .. }) => {
                seen.errors.push(format!("{} (from {:?})", error, source))
            }
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(_) => break,
        }
    }
}

/// Stops the flow and the main loop when the test ends, also on a failed
/// assertion.
struct Started {
    manager: PipelineManager,
    main_loop: gst::glib::MainLoop,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Started {
    fn drop(&mut self) {
        let _ = self.manager.stop();
        self.main_loop.quit();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn count_buffers(pad: &gst::Pad) -> Arc<AtomicU64> {
    let count = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&count);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
        seen.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    count
}

/// Which element of the multiview fails.
#[derive(Clone, Copy)]
enum Fail {
    /// Behind `mv_comp`: its walk covers every sink pad of the compositor.
    AfterCompositor,
    /// In front of `mv_comp`, on the feed from the program tee.
    PgmFeed,
}

impl Fail {
    fn element(self, backend: Backend) -> &'static str {
        match (self, backend) {
            (Fail::AfterCompositor, _) => "capsfilter_mv",
            (Fail::PgmFeed, Backend::Cpu) => "capsfilter_pgm_mv",
            // The GL builder has no capsfilter on this feed: its queue is the
            // element in front of the compositor.
            (Fail::PgmFeed, Backend::Gpu) => "queue_pgm_mv",
        }
    }
}

/// Two live sources feed the two inputs, source 0 also feeds `rec` (a counting
/// leg that stands in for a recording). One queue and fakesink consumer on
/// PGM and one on the multiview.
fn flow_with(block_id: &str, backend: Backend, num_pips: u32) -> Flow {
    let mut flow = Flow::new(format!("vm_mv_containment_{block_id}"));
    let mut block = mixer_block(block_id, backend);
    if num_pips > 0 {
        block
            .properties
            .insert("num_pips".to_string(), PV::String(num_pips.to_string()));
    }
    flow.blocks.push(block);
    for src in ["src0", "src1"] {
        flow.elements
            .push(elem(src, "videotestsrc", vec![("is-live", PV::Bool(true))]));
    }
    flow.elements
        .push(elem("rec", "fakesink", vec![("sync", PV::Bool(false))]));
    flow.elements.push(elem("rec_q", "queue", vec![]));
    link(&mut flow, "rec_q:src", "rec:sink");
    link(&mut flow, "src0:src", "rec_q:sink");
    link(&mut flow, "src0:src", &format!("{block_id}:video_in_0"));
    link(&mut flow, "src1:src", &format!("{block_id}:video_in_1"));
    for (sink, output) in [("pgm_ok", "pgm_out"), ("mv_ok", "multiview_out")] {
        flow.elements
            .push(elem(sink, "fakesink", vec![("sync", PV::Bool(false))]));
        flow.elements
            .push(elem(&format!("{sink}_q"), "queue", vec![]));
        link(&mut flow, &format!("{sink}_q:src"), &format!("{sink}:sink"));
        link(
            &mut flow,
            &format!("{block_id}:{output}"),
            &format!("{sink}_q:sink"),
        );
    }
    flow
}

/// Send what the failing element's sink pad holds (stream-start, caps, segment)
/// on to its src pad, if the src pad has no segment yet.
///
/// The chain function made by `make_fail` replaces the element's own, and
/// pushes the buffer straight out of the src pad. An element that forwards
/// events itself (a capsfilter) has sent them by then. A `queue` has not: it
/// hands serialized events to its streaming task, which sends them on its own
/// thread, so on a loaded runner the first buffer reached the compositor before
/// the segment. `GstVideoAggregator` asserts on that (`fill_queues`, SIGABRT),
/// which ended the whole `it` binary on unrelated PRs (#1568). A real queue
/// never does this: its task sends the events before the first buffer it pops.
fn send_sticky_events(sink: &gst::Pad, src: &gst::Pad) {
    if src.sticky_event::<gst::event::Segment>(0).is_some() {
        return;
    }
    let mut held = Vec::new();
    sink.sticky_events_foreach(|event| {
        if event.type_() != gst::EventType::Eos {
            held.push(event.clone());
        }
        std::ops::ControlFlow::Continue(gst::EventForeachAction::Keep)
    });
    for event in held {
        src.push_event(event);
    }
}

/// Make `element` fail as a real one does: after `PASS_FIRST` buffers its chain
/// function posts an element error and answers `Error`. Until then it passes
/// the buffer on its src pad, which is all a passthrough capsfilter does. The
/// closure holds no GStreamer object: the element comes in as `parent`.
fn make_fail(element: &gst::Element) {
    let sink = element.static_pad("sink").expect("sink pad");
    let passed = AtomicU64::new(0);
    // SAFETY: set before the flow starts, from the test thread, and the
    // closure does not panic: it reads its arguments checked.
    unsafe {
        sink.set_chain_function(move |pad, parent, buffer| {
            let Some(element) = parent.and_then(|p| p.downcast_ref::<gst::Element>()) else {
                return Err(gst::FlowError::Error);
            };
            if passed.fetch_add(1, Ordering::Relaxed) < PASS_FIRST {
                return match element.static_pad("src") {
                    Some(src) => {
                        send_sticky_events(pad, &src);
                        src.push(buffer)
                    }
                    None => Err(gst::FlowError::NotLinked),
                };
            }
            gst::element_error!(
                element,
                gst::StreamError::Failed,
                ("injected failure in the multiview")
            );
            Err(gst::FlowError::Error)
        });
    }
}

fn run(block_id: &str, backend: Backend, num_pips: u32, fail: Fail) {
    gst::init().unwrap();
    common::init_static_plugins();
    if !ready(backend) || !common::plugins_available(&["fakesink", "queue", "tee", "capsfilter"]) {
        return;
    }
    strom::gpu::detect_gpu_capabilities();

    // The bus watch is a glib signal watch: it only dispatches while a main
    // loop runs. The real app has one; a test does not.
    let main_loop = gst::glib::MainLoop::new(None, false);
    let thread = {
        let ml = main_loop.clone();
        std::thread::spawn(move || ml.run())
    };

    let events = EventBroadcaster::with_capacity(4096);
    let mut rx = events.subscribe();
    let flow = flow_with(block_id, backend, num_pips);
    let manager = common::manager::build_with(&flow, events, std::env::temp_dir())
        .expect("build the flow with the vision mixer");
    let mut started = Started {
        manager,
        main_loop,
        thread: Some(thread),
    };

    let pipeline = started.manager.pipeline().clone();
    let by_name = |name: &str| {
        pipeline
            .by_name(name)
            .unwrap_or_else(|| panic!("{name} in the pipeline"))
    };
    let failing = format!("{block_id}:{}", fail.element(backend));
    make_fail(&by_name(&failing));

    // Watched: PGM, the recording leg on input 0 and input 1 at its source.
    let watched: Vec<(&str, Arc<AtomicU64>)> = vec![
        (
            "pgm_ok",
            count_buffers(&by_name("pgm_ok").static_pad("sink").unwrap()),
        ),
        (
            "rec",
            count_buffers(&by_name("rec").static_pad("sink").unwrap()),
        ),
        (
            "src1",
            count_buffers(&by_name("src1").static_pad("src").unwrap()),
        ),
    ];
    let guards: Vec<String> = pipeline
        .iterate_recurse()
        .into_iter()
        .filter_map(Result::ok)
        .map(|e| e.name().to_string())
        .filter(|n| n.contains(":mv_guard_"))
        .collect();
    // Guards the builders must have made: the program feed, each input's
    // thumbnail and PVW feed, one per PiP and input, the overlay and, with
    // PiPs, the underlays of the multiview (PVW and tiles).
    let n = 2usize;
    let p = num_pips as usize;
    let expected = 1 + 2 * n + p * n + 1 + if p > 0 { n + p * n } else { 0 };
    assert_eq!(
        guards.len(),
        expected,
        "multiview guards in the pipeline: {guards:?}"
    );

    started.manager.start().expect("start the flow");

    // The failure arrives as a contained warning for the mixer's block.
    let mut seen = Seen::default();
    let deadline = Instant::now() + DEADLINE;
    while !seen.warnings.iter().any(|(_, _, c)| c.is_some()) {
        assert!(
            Instant::now() < deadline,
            "no contained PipelineWarning in {DEADLINE:?}; warnings: {:?}; errors: {:?}",
            seen.warnings,
            seen.errors
        );
        std::thread::sleep(Duration::from_millis(20));
        drain(&mut rx, &mut seen);
    }

    // The program, the recording leg and the other input keep going after it.
    let before: Vec<u64> = watched
        .iter()
        .map(|(_, count)| count.load(Ordering::Relaxed))
        .collect();
    std::thread::sleep(WINDOW);
    drain(&mut rx, &mut seen);
    for ((name, count), before) in watched.iter().zip(before) {
        let in_window = count.load(Ordering::Relaxed) - before;
        assert!(
            in_window >= MIN_IN_WINDOW,
            "{name} received {in_window} buffers in {WINDOW:?} after the multiview failed; it \
             should have kept running (at least {MIN_IN_WINDOW}); warnings: {:?}; errors: {:?}",
            seen.warnings,
            seen.errors
        );
    }

    // What Open Live ends a production for must not have been posted.
    assert!(
        seen.errors.is_empty(),
        "the multiview's failure was posted as an error: {:?}",
        seen.errors
    );
    // Every contained warning names the mixer's block and the multiview.
    let expected = ContainedFailure {
        block_id: block_id.to_string(),
        part: Some("multiviewer".to_string()),
    };
    for (source, text, contained) in &seen.warnings {
        assert_eq!(
            contained.as_ref(),
            Some(&expected),
            "warning from {source:?} ({text:?}) has the wrong contained field"
        );
    }
    assert!(
        seen.warnings
            .iter()
            .any(|(source, _, _)| source.starts_with(&format!("{block_id}:"))),
        "no warning from an element of the mixer: {:?}",
        seen.warnings
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_element_behind_the_cpu_multiview_compositor_is_contained() {
    run("vm_mvc_cpu_after", Backend::Cpu, 0, Fail::AfterCompositor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_element_behind_the_cpu_multiview_compositor_with_pips_is_contained() {
    run(
        "vm_mvc_cpu_pip_after",
        Backend::Cpu,
        1,
        Fail::AfterCompositor,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_element_in_the_cpu_multiview_program_feed_is_contained() {
    run("vm_mvc_cpu_pgm", Backend::Cpu, 0, Fail::PgmFeed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_element_behind_the_gpu_multiview_compositor_is_contained() {
    run("vm_mvc_gpu_after", Backend::Gpu, 1, Fail::AfterCompositor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_element_in_the_gpu_multiview_program_feed_is_contained() {
    run("vm_mvc_gpu_pgm", Backend::Gpu, 0, Fail::PgmFeed);
}
