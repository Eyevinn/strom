//! A failing vision mixer must not stop the sources that feed it, nor their
//! recordings (#1428, place 3 of #1423).
//!
//! A source with several consumers feeds them through a `tee` (`auto_tee_*`,
//! `allow-not-linked`, as in `construction.rs`). The tee hands each branch's
//! flow return back upstream, so a mixer that answers `ERROR` at one of its
//! inputs used to stop the source and the recording on the tee's other leg
//! (#1413). Each video input of the mixer now starts with a `StromBranchGuard`
//! (`blocks::builtin::branch_guard`), which answers `OK` upstream, drops the
//! input from then on, and posts one warning on the bus.
//!
//! The mixer is built through the real `VisionMixerBuilder`, in a flow run by a
//! real `PipelineManager`. Input 0 shares its source with a counting `appsink`
//! that stands in for the recording; input 1 has its own source. The failure
//! is forced inside the mixer, after `queue_0`: a BUFFER probe on `queue_0`'s
//! src pad refuses every buffer with `ERROR`, where an element further in
//! would answer. Test-only probe, so it may count and refuse as it likes.
//!
//! The tests fail with the guard replaced by a plain `identity` in
//! `PipelineParams::add_input_guard`: the source and the recording stop within
//! a buffer or two of the refusal, and no warning from the guard arrives.
//!
//! The warning is read from the `StromEvent` stream of the flow's own bus
//! handler, so it also shows the repeat gate in the handler lets it through.
//!
//! Both tests run with the other GL tests (`serial(gl)`, #1095), since both
//! probe GL. The GL one skips when the host cannot create a GL context, unless
//! `STROM_REQUIRE_GL` is set.

use crate::common;
use crate::vision_mixer_input_format::{elem, link, mixer_block, ready, Backend};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::{Flow, PropertyValue as PV, StromEvent};
use tokio::sync::broadcast::error::TryRecvError;

/// Fewest buffers each watched leg must receive in `WINDOW`: a third of what a
/// 30 fps source delivers, so only a stopped leg falls short.
const MIN_IN_WINDOW: u64 = 30;

/// How long the legs are watched after the failure was reported.
const WINDOW: Duration = Duration::from_secs(3);

/// How long a test waits for something that must happen. A cold software-GL
/// runner can take many seconds to the first frame.
const DEADLINE: Duration = Duration::from_secs(30);

/// What the flow's bus handler broadcast, as (source, text) and error texts.
#[derive(Default)]
struct Seen {
    warnings: Vec<(String, String)>,
    /// The `contained` field of each warning, in step with `warnings`.
    contained: Vec<Option<strom_types::ContainedFailure>>,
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
            }) => {
                seen.warnings.push((source.unwrap_or_default(), warning));
                seen.contained.push(contained);
            }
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

/// Count the buffers that cross `pad`.
fn count_buffers(pad: &gst::Pad) -> Arc<AtomicU64> {
    let count = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&count);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
        seen.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    count
}

/// Two live sources. `src0` feeds input 0 and the `rec` appsink, so Strom puts
/// a tee on it. `src1` feeds input 1. Both outputs of the mixer go to a sink.
fn containment_flow(block_id: &str, backend: Backend) -> Flow {
    let mut flow = Flow::new(format!("vm_containment_{block_id}"));
    flow.blocks.push(mixer_block(block_id, backend));
    for src in ["src0", "src1"] {
        let source = elem(src, "videotestsrc", vec![("is-live", PV::Bool(true))]);
        flow.elements.push(source);
    }
    let rec = elem(
        "rec",
        "appsink",
        vec![
            ("sync", PV::Bool(false)),
            ("max-buffers", PV::UInt(1)),
            ("drop", PV::Bool(true)),
        ],
    );
    flow.elements.push(rec);
    for sink in ["pgm_sink", "mv_sink"] {
        let fakesink = elem(sink, "fakesink", vec![("sync", PV::Bool(false))]);
        flow.elements.push(fakesink);
    }
    link(&mut flow, "src0:src", &format!("{block_id}:video_in_0"));
    link(&mut flow, "src0:src", "rec:sink");
    link(&mut flow, "src1:src", &format!("{block_id}:video_in_1"));
    link(&mut flow, &format!("{block_id}:pgm_out"), "pgm_sink:sink");
    link(
        &mut flow,
        &format!("{block_id}:multiview_out"),
        "mv_sink:sink",
    );
    flow
}

fn run(block_id: &str, backend: Backend) {
    gst::init().unwrap();
    common::init_static_plugins();
    if !ready(backend) || !common::plugins_available(&["appsink", "fakesink", "queue"]) {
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
    let flow = containment_flow(block_id, backend);
    let manager = common::manager::build_with(&flow, events, std::env::temp_dir())
        .expect("build the flow with the vision mixer");
    let mut started = Started {
        manager,
        main_loop,
        thread: Some(thread),
    };

    let pipeline = started.manager.pipeline().clone();
    let pad = |element: &str, pad: &str| {
        pipeline
            .by_name(element)
            .unwrap_or_else(|| panic!("{element} in the pipeline"))
            .static_pad(pad)
            .unwrap_or_else(|| panic!("{element} has no {pad} pad"))
    };
    let recording = count_buffers(&pad("rec", "sink"));
    let other_input = count_buffers(&pad(&format!("{block_id}:queue_1"), "src"));
    // The failure, inside the mixer and after the input's queue: every buffer
    // that leaves `queue_0` is refused with ERROR.
    let queue_src = pad(&format!("{block_id}:queue_0"), "src");
    queue_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
        let _ = info.data.take();
        info.flow_res = Err(gst::FlowError::Error);
        gst::PadProbeReturn::Handled
    });

    started.manager.start().expect("start the flow");

    // The guard reports the failure.
    let guard_name = format!("{block_id}:guard_0");
    let mut seen = Seen::default();
    let deadline = Instant::now() + DEADLINE;
    while !seen.warnings.iter().any(|(src, _)| *src == guard_name) {
        assert!(
            Instant::now() < deadline,
            "no PipelineWarning from {guard_name} in {DEADLINE:?}: {:?}, {:?}",
            seen.warnings,
            seen.errors
        );
        std::thread::sleep(Duration::from_millis(20));
        drain(&mut rx, &mut seen);
    }

    // The recording leg and the other input keep going after it.
    let rec_before = recording.load(Ordering::Relaxed);
    let other_before = other_input.load(Ordering::Relaxed);
    std::thread::sleep(WINDOW);
    let rec_in_window = recording.load(Ordering::Relaxed) - rec_before;
    let other_in_window = other_input.load(Ordering::Relaxed) - other_before;
    drain(&mut rx, &mut seen);
    assert!(
        rec_in_window >= MIN_IN_WINDOW,
        "the recording leg received {rec_in_window} buffers in {WINDOW:?} after the mixer \
         failed; it should have kept running (at least {MIN_IN_WINDOW})"
    );
    assert!(
        other_in_window >= MIN_IN_WINDOW,
        "input 1 received {other_in_window} buffers in {WINDOW:?} after input 0's mixer \
         branch failed; it should have kept running (at least {MIN_IN_WINDOW})"
    );

    // One warning, from the guard of the mixer block, saying what happened.
    let from_mixer: Vec<_> = seen
        .warnings
        .iter()
        .filter(|(src, _)| src.starts_with(&format!("{block_id}:")))
        .collect();
    assert_eq!(
        from_mixer.len(),
        1,
        "expected one warning from the mixer block, got {:?}",
        seen.warnings
    );
    assert_eq!(from_mixer[0].0, guard_name);
    // The warning says, as data, which block and part were contained.
    let index = seen
        .warnings
        .iter()
        .position(|(src, _)| *src == guard_name)
        .expect("the guard's warning");
    assert_eq!(
        seen.contained[index],
        Some(strom_types::ContainedFailure {
            block_id: block_id.to_string(),
            part: Some("input".to_string()),
        }),
        "the guard's warning has the wrong contained field"
    );
    assert!(
        from_mixer[0]
            .1
            .contains("stays off until the flow restarts"),
        "the warning does not say the input stays off: {:?}",
        from_mixer[0].1
    );

    // Nothing outside the mixer failed the flow.
    let outside: Vec<_> = seen
        .errors
        .iter()
        .filter(|e| !e.contains(&format!("\"{block_id}:")))
        .collect();
    assert!(
        outside.is_empty(),
        "an element outside the mixer posted an error: {outside:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_cpu_mixer_does_not_stop_its_inputs_or_their_recording() {
    run("vm_contain_cpu", Backend::Cpu);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_gpu_mixer_does_not_stop_its_inputs_or_their_recording() {
    run("vm_contain_gpu", Backend::Gpu);
}
