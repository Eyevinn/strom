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
//! real `PipelineManager`. Each of the two outputs has two `fakesink`
//! consumers, `<output>_ok` and `<output>_bad`. The failure is forced at the
//! `_bad` sink: a BUFFER probe on its sink pad refuses every buffer with
//! `ERROR`. Test-only probe, so it may refuse as it likes.
//!
//! The tests fail with the guards left out of `construction.rs`: the tee returns
//! the `ERROR`, the mixer's output stops and so do the other consumers, and no
//! warning from the consumer's guard arrives.
//!
//! The warning is read from the `StromEvent` stream of the flow's own bus
//! handler, so it also shows the repeat gate in the handler lets it through.
//!
//! The GL tests run with the other GL tests (`serial(gl)`, #1095). They skip
//! when the host cannot create a GL context, unless `STROM_REQUIRE_GL` is set.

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
    errors: Vec<String>,
}

fn drain(rx: &mut tokio::sync::broadcast::Receiver<StromEvent>, seen: &mut Seen) {
    loop {
        match rx.try_recv() {
            Ok(StromEvent::PipelineWarning {
                warning, source, ..
            }) => seen.warnings.push((source.unwrap_or_default(), warning)),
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

/// The names of the `*:mixer_out_guard_*` elements in the pipeline.
fn guard_names(pipeline: &gst::Pipeline) -> Vec<String> {
    pipeline
        .iterate_recurse()
        .into_iter()
        .filter_map(Result::ok)
        .map(|element| element.name().to_string())
        .filter(|name| name.contains(":mixer_out_guard_"))
        .collect()
}

/// Which output of the mixer has the failing consumer.
#[derive(Clone, Copy)]
enum Failing {
    Pgm,
    Multiview,
}

impl Failing {
    fn prefix(self) -> &'static str {
        match self {
            Failing::Pgm => "pgm",
            Failing::Multiview => "mv",
        }
    }
}

/// Two live sources feed the two inputs. PGM goes to `pgm_ok` and `pgm_bad`,
/// multiview to `mv_ok` and `mv_bad`, so Strom puts a tee on each output.
fn containment_flow(block_id: &str, backend: Backend) -> Flow {
    let mut flow = Flow::new(format!("vm_out_containment_{block_id}"));
    flow.blocks.push(mixer_block(block_id, backend));
    for src in ["src0", "src1"] {
        let source = elem(src, "videotestsrc", vec![("is-live", PV::Bool(true))]);
        flow.elements.push(source);
    }
    // Each consumer is a queue and a fakesink, as a real consumer has an input
    // queue. Without the queue a tee blocks in the first branch's preroll and
    // the other branches never get a buffer, so the flow cannot reach PLAYING.
    for sink in ["pgm_ok", "pgm_bad", "mv_ok", "mv_bad"] {
        let fakesink = elem(sink, "fakesink", vec![("sync", PV::Bool(false))]);
        flow.elements.push(fakesink);
        flow.elements
            .push(elem(&format!("{sink}_q"), "queue", vec![]));
        link(&mut flow, &format!("{sink}_q:src"), &format!("{sink}:sink"));
    }
    link(&mut flow, "src0:src", &format!("{block_id}:video_in_0"));
    link(&mut flow, "src1:src", &format!("{block_id}:video_in_1"));
    for sink in ["pgm_ok", "pgm_bad"] {
        link(
            &mut flow,
            &format!("{block_id}:pgm_out"),
            &format!("{sink}_q:sink"),
        );
    }
    for sink in ["mv_ok", "mv_bad"] {
        link(
            &mut flow,
            &format!("{block_id}:multiview_out"),
            &format!("{sink}_q:sink"),
        );
    }
    flow
}

fn run(block_id: &str, backend: Backend, failing: Failing) {
    gst::init().unwrap();
    common::init_static_plugins();
    if !ready(backend) || !common::plugins_available(&["fakesink", "queue", "tee"]) {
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
    let sink_pad = |element: &str| {
        pipeline
            .by_name(element)
            .unwrap_or_else(|| panic!("{element} in the pipeline"))
            .static_pad("sink")
            .unwrap_or_else(|| panic!("{element} has no sink pad"))
    };
    let bad = format!("{}_bad", failing.prefix());
    // Every consumer but the failing one is watched.
    let watched: Vec<(String, Arc<AtomicU64>)> = ["pgm_ok", "pgm_bad", "mv_ok", "mv_bad"]
        .into_iter()
        .filter(|name| *name != bad)
        .map(|name| (name.to_string(), count_buffers(&sink_pad(name))))
        .collect();
    // The failure, outside the mixer: every buffer on its way to the consumer
    // is refused with ERROR. The probe sits on the src pad of the guard in
    // front of the consumer, the pad that pushes into it, so the refusal is the
    // return of that push, as a consumer's own `ERROR` would be. (A first version
    // put the probe on the consumer's sink pad; in CI no guard latched and no
    // warning came. The likely cause, UNVERIFIED, is that a flow return set by a
    // probe on a sink pad does not reach the pusher, while it does on the
    // pushing pad, which is how the vision mixer input test forces its failure.)
    let guard_prefix = format!("{bad}_q:");
    let guards = guard_names(&pipeline);
    let guard_of_bad = guards
        .iter()
        .find(|name| name.starts_with(&guard_prefix))
        .unwrap_or_else(|| {
            panic!("no guard named {guard_prefix}* was built; guards in the pipeline: {guards:?}")
        });
    let passed = AtomicU64::new(0);
    pipeline
        .by_name(guard_of_bad)
        .and_then(|guard| guard.static_pad("src"))
        .expect("the guard has a src pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            // Let the first buffers through so the flow prerolls and reaches
            // PLAYING: a consumer that never gets a buffer never prerolls.
            if passed.fetch_add(1, Ordering::Relaxed) < PASS_FIRST {
                return gst::PadProbeReturn::Ok;
            }
            let _ = info.data.take();
            info.flow_res = Err(gst::FlowError::Error);
            gst::PadProbeReturn::Handled
        });
    let all_sinks: Vec<(String, Arc<AtomicU64>)> = ["pgm_ok", "pgm_bad", "mv_ok", "mv_bad"]
        .into_iter()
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
    while !seen
        .warnings
        .iter()
        .any(|(src, _)| src.starts_with(&guard_prefix))
    {
        assert!(
            Instant::now() < deadline,
            "no PipelineWarning from {guard_prefix}* in {DEADLINE:?}; {}",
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
    let from_consumer: Vec<_> = seen
        .warnings
        .iter()
        .filter(|(src, _)| src.starts_with(&guard_prefix))
        .collect();
    assert_eq!(
        from_consumer.len(),
        1,
        "expected one warning from {guard_prefix}*, got {:?}",
        seen.warnings
    );
    assert!(
        from_consumer[0]
            .1
            .contains("stays off until the flow restarts"),
        "the warning does not say the input stays off: {:?}",
        from_consumer[0].1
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
async fn a_failing_pgm_consumer_does_not_stop_the_cpu_mixer_or_the_others() {
    run("vm_outc_cpu_pgm", Backend::Cpu, Failing::Pgm);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_multiview_consumer_does_not_stop_the_cpu_mixer_or_the_others() {
    run("vm_outc_cpu_mv", Backend::Cpu, Failing::Multiview);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_pgm_consumer_does_not_stop_the_gpu_mixer_or_the_others() {
    run("vm_outc_gpu_pgm", Backend::Gpu, Failing::Pgm);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn a_failing_multiview_consumer_does_not_stop_the_gpu_mixer_or_the_others() {
    run("vm_outc_gpu_mv", Backend::Gpu, Failing::Multiview);
}
