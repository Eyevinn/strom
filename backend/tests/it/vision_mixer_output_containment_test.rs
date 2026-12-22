//! A failing consumer outside the vision mixer must not stop the mixer or the
//! other consumers of its outputs (#1429, place 4 of #1423).
//!
//! An output of the mixer with several consumers feeds them through a `tee`
//! (`auto_tee_*`, `allow-not-linked`, as in `construction.rs`). The tee hands
//! each branch's flow return back upstream, so one consumer that answers
//! `ERROR` used to stop the mixer's output and every other consumer with it.
//! Each link that leaves PGM or multiview now goes through a `StromBranchGuard`
//! (`PipelineManager::guard_mixer_output_consumers`), named for the consumer,
//! which answers `OK` upstream, drops the input from then on and posts one
//! warning on the bus.
//!
//! The mixer is built through the real `VisionMixerBuilder`, in a flow run by a
//! real `PipelineManager`. The failing consumer fails by itself: it is an
//! `appsink` (`async=false`, so it needs no preroll) whose `new_sample`
//! callback answers `ERROR` after `PASS_FIRST` samples. Nothing in the test
//! looks for the guard or injects the failure into it, so with no guard the
//! `ERROR` goes back through the tee (or, with one consumer, straight into the
//! mixer's output queue) as a real consumer's would. The guards in the pipeline
//! are only listed in the failure message.
//!
//! Three shapes: PGM with two consumers (`pgm_ok`, `pgm_bad`) and multiview with
//! two (`mv_ok`, `mv_bad`) where the PGM one fails; the same where a multiview
//! one fails; and one consumer on each output (`pgm_ok`, `mv_bad`) where the
//! multiview one fails, so no tee is involved. Input 0 also feeds `rec`, a
//! counting leg that stands in for a recording; input 1 is counted on its
//! source's src pad. All of them must keep receiving buffers in the same window
//! as the other consumers.
//!
//! The tests are meant to fail with the guards left out of `construction.rs`:
//! the `ERROR` stops the mixer's output, the other consumers, the inputs and
//! the recording leg, and no warning from the consumer arrives.
//!
//! The warning is read from the `StromEvent` stream of the flow's own bus
//! handler, so it also shows the repeat gate in the handler lets it through.
//!
//! Every test runs with the other GL tests (`serial(gl)`, #1095), the CPU ones
//! too: each calls `strom::gpu::detect_gpu_capabilities`, which creates an EGL
//! display and context, and that races the GL context creation of the GPU tests
//! on Mesa's software rasteriser (#1643). The same rule and its reason are in
//! `vision_mixer_input_format_test.rs`. The GL tests skip when the host cannot
//! create a GL context, unless `STROM_REQUIRE_GL` is set.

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

/// Fewest buffers each watched consumer must receive in `WINDOW`. The
/// multiview may run slower than PGM, so this is low: a stopped consumer gets
/// none.
const MIN_IN_WINDOW: u64 = 10;

/// Buffers the failing consumer takes before it starts to refuse.
const PASS_FIRST: u64 = 5;

/// How long the consumers are watched after the failure was reported.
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

/// The names of the `*:mixer_out_guard_*` elements in the pipeline. Only for
/// the failure message: no assertion depends on finding one.
fn guard_names(pipeline: &gst::Pipeline) -> Vec<String> {
    pipeline
        .iterate_recurse()
        .into_iter()
        .filter_map(Result::ok)
        .map(|element| element.name().to_string())
        .filter(|name| name.contains(":mixer_out_guard_"))
        .collect()
}

/// Which consumers the flow has and which one fails.
#[derive(Clone, Copy)]
enum Shape {
    /// Two consumers on each output; the PGM `_bad` one fails.
    SharedPgm,
    /// Two consumers on each output; the multiview `_bad` one fails.
    SharedMultiview,
    /// One consumer on each output (no tee); the multiview one fails.
    SingleMultiview,
}

impl Shape {
    fn consumers(self) -> &'static [&'static str] {
        const SHARED: &[&str] = &["pgm_ok", "pgm_bad", "mv_ok", "mv_bad"];
        const SINGLE: &[&str] = &["pgm_ok", "mv_bad"];
        match self {
            Shape::SharedPgm | Shape::SharedMultiview => SHARED,
            Shape::SingleMultiview => SINGLE,
        }
    }

    fn bad(self) -> &'static str {
        match self {
            Shape::SharedPgm => "pgm_bad",
            Shape::SharedMultiview | Shape::SingleMultiview => "mv_bad",
        }
    }
}

/// Two live sources feed the two inputs, and source 0 also feeds `rec`.
/// Each consumer is linked to PGM (`pgm_*`) or multiview (`mv_*`), so Strom
/// puts a tee on an output with two of them.
fn containment_flow(block_id: &str, backend: Backend, shape: Shape) -> Flow {
    let mut flow = Flow::new(format!("vm_out_containment_{block_id}"));
    flow.blocks.push(mixer_block(block_id, backend));
    for src in ["src0", "src1"] {
        let source = elem(src, "videotestsrc", vec![("is-live", PV::Bool(true))]);
        flow.elements.push(source);
    }
    // The recording leg: a queue and a counting sink behind source 0, which
    // Strom tees between the mixer input and this leg.
    flow.elements
        .push(elem("rec", "fakesink", vec![("sync", PV::Bool(false))]));
    flow.elements.push(elem("rec_q", "queue", vec![]));
    link(&mut flow, "rec_q:src", "rec:sink");
    link(&mut flow, "src0:src", "rec_q:sink");
    link(&mut flow, "src0:src", &format!("{block_id}:video_in_0"));
    link(&mut flow, "src1:src", &format!("{block_id}:video_in_1"));
    for sink in shape.consumers().iter().copied() {
        let output = if sink.starts_with("pgm") {
            "pgm_out"
        } else {
            "multiview_out"
        };
        if sink == shape.bad() {
            // The failing consumer is linked directly: its own element fails,
            // and `async=false` means it does not wait for a first buffer, so
            // it does not hold the flow in PAUSED. Its callbacks are set on
            // the built element before the flow starts.
            let appsink = elem(
                sink,
                "appsink",
                vec![("sync", PV::Bool(false)), ("async", PV::Bool(false))],
            );
            flow.elements.push(appsink);
            link(
                &mut flow,
                &format!("{block_id}:{output}"),
                &format!("{sink}:sink"),
            );
        } else {
            // Each other consumer is a queue and a fakesink, as a real consumer
            // has an input queue. Without the queue a tee blocks in the first
            // branch's preroll and the other branches never get a buffer.
            let fakesink = elem(sink, "fakesink", vec![("sync", PV::Bool(false))]);
            flow.elements.push(fakesink);
            flow.elements
                .push(elem(&format!("{sink}_q"), "queue", vec![]));
            link(&mut flow, &format!("{sink}_q:src"), &format!("{sink}:sink"));
            link(
                &mut flow,
                &format!("{block_id}:{output}"),
                &format!("{sink}_q:sink"),
            );
        }
    }
    flow
}

fn run(block_id: &str, backend: Backend, shape: Shape) {
    gst::init().unwrap();
    common::init_static_plugins();
    if !ready(backend) || !common::plugins_available(&["fakesink", "queue", "tee", "appsink"]) {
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
    let flow = containment_flow(block_id, backend, shape);
    let manager = common::manager::build_with(&flow, events, std::env::temp_dir())
        .expect("build the flow with the vision mixer");
    let mut started = Started {
        manager,
        main_loop,
        thread: Some(thread),
    };

    let pipeline = started.manager.pipeline().clone();
    let sink_pad = |element: &str| {
        pipeline
            .by_name(element)
            .unwrap_or_else(|| panic!("{element} in the pipeline"))
            .static_pad("sink")
            .unwrap_or_else(|| panic!("{element} has no sink pad"))
    };
    let bad = shape.bad();
    // The failing consumer fails by itself: after PASS_FIRST samples its
    // callback answers ERROR to whoever pushed. The first buffers pass so the
    // flow is running before it refuses. The callback holds no GStreamer
    // object: it gets the appsink as its argument.
    let passed = AtomicU64::new(0);
    pipeline
        .by_name(bad)
        .and_then(|element| element.downcast::<gstreamer_app::AppSink>().ok())
        .expect("the failing consumer is an appsink")
        .set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let _ = sink.pull_sample();
                    if passed.fetch_add(1, Ordering::Relaxed) < PASS_FIRST {
                        Ok(gst::FlowSuccess::Ok)
                    } else {
                        Err(gst::FlowError::Error)
                    }
                })
                .build(),
        );
    // The consumer's warning is named for the consumer: `<id>:...`, or
    // `<id>_q:...` when the consumer's input is a queue.
    let consumer_prefix = format!("{bad}:");
    let consumer_q_prefix = format!("{bad}_q:");
    let from_consumer =
        |src: &str| src.starts_with(&consumer_prefix) || src.starts_with(&consumer_q_prefix);
    // Watched: every consumer but the failing one, the recording leg on input
    // 0, and input 1 at its source.
    let mut watched: Vec<(String, Arc<AtomicU64>)> = shape
        .consumers()
        .iter()
        .copied()
        .filter(|name| *name != bad)
        .map(|name| (name.to_string(), count_buffers(&sink_pad(name))))
        .collect();
    watched.push(("rec".to_string(), count_buffers(&sink_pad("rec"))));
    let src1_pad = pipeline
        .by_name("src1")
        .and_then(|element| element.static_pad("src"))
        .expect("src1 has a src pad");
    watched.push(("src1".to_string(), count_buffers(&src1_pad)));
    let all_sinks: Vec<(String, Arc<AtomicU64>)> = shape
        .consumers()
        .iter()
        .copied()
        .map(|name| (name.to_string(), count_buffers(&sink_pad(name))))
        .collect();
    let report = |seen: &Seen| {
        format!(
            "guards in the pipeline: {:?}; buffers per sink so far: {:?}; warnings: {:?}; \
             errors: {:?}",
            guard_names(&pipeline),
            all_sinks
                .iter()
                .map(|(name, count)| (name.as_str(), count.load(Ordering::Relaxed)))
                .collect::<Vec<_>>(),
            seen.warnings,
            seen.errors
        )
    };

    started.manager.start().expect("start the flow");

    // The consumer's guard reports the failure, from a name that starts with
    // the consumer's id.
    let mut seen = Seen::default();
    let deadline = Instant::now() + DEADLINE;
    while !seen.warnings.iter().any(|(src, _)| from_consumer(src)) {
        assert!(
            Instant::now() < deadline,
            "no PipelineWarning from {bad} in {DEADLINE:?}; {}",
            report(&seen)
        );
        std::thread::sleep(Duration::from_millis(20));
        drain(&mut rx, &mut seen);
    }

    // The mixer and the other consumers keep going after it.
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
            "{name} received {in_window} buffers in {WINDOW:?} after {bad} failed; it should \
             have kept running (at least {MIN_IN_WINDOW}); {}",
            report(&seen)
        );
    }

    // One warning, from the failing consumer's guard, saying what happened.
    let own: Vec<_> = seen
        .warnings
        .iter()
        .filter(|(src, _)| from_consumer(src))
        .collect();
    assert_eq!(
        own.len(),
        1,
        "expected one warning from {bad}, got {:?}",
        seen.warnings
    );
    assert!(
        own[0].1.contains("stays off until the flow restarts"),
        "the warning does not say the input stays off: {:?}",
        own[0].1
    );

    // The warning says, as data, that the consumer was contained, not the
    // mixer.
    let index = seen
        .warnings
        .iter()
        .position(|(src, _)| from_consumer(src))
        .expect("the consumer's warning");
    assert_eq!(
        seen.contained[index],
        Some(strom_types::ContainedFailure {
            block_id: bad.to_string(),
            part: None,
        }),
        "the consumer's warning has the wrong contained field"
    );

    // Nothing is attributed to the mixer's block, which Open Live would end the
    // production for, and nothing failed the flow.
    let mixer_prefix = format!("{block_id}:");
    assert!(
        !seen
            .warnings
            .iter()
            .any(|(src, _)| src.starts_with(&mixer_prefix)),
        "a warning carries the mixer's block id: {:?}",
        seen.warnings
    );
    assert!(
        seen.errors.is_empty(),
        "the flow posted an error: {:?}",
        seen.errors
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_pgm_consumer_does_not_stop_the_cpu_mixer_or_the_others() {
    run("vm_outc_cpu_pgm", Backend::Cpu, Shape::SharedPgm);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_multiview_consumer_does_not_stop_the_cpu_mixer_or_the_others() {
    run("vm_outc_cpu_mv", Backend::Cpu, Shape::SharedMultiview);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_single_multiview_consumer_does_not_stop_the_cpu_mixer_or_the_inputs() {
    run("vm_outc_cpu_single", Backend::Cpu, Shape::SingleMultiview);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_pgm_consumer_does_not_stop_the_gpu_mixer_or_the_others() {
    run("vm_outc_gpu_pgm", Backend::Gpu, Shape::SharedPgm);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_multiview_consumer_does_not_stop_the_gpu_mixer_or_the_others() {
    run("vm_outc_gpu_mv", Backend::Gpu, Shape::SharedMultiview);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_single_multiview_consumer_does_not_stop_the_gpu_mixer_or_the_inputs() {
    run("vm_outc_gpu_single", Backend::Gpu, Shape::SingleMultiview);
}
