//! A consumer of an audio mixer output that ends must not silence the mixer's
//! channels (#933).
//!
//! Every output of `builtin.mixer` (main, monitor, aux, N-1 return) ends in a `tee` with
//! `allow-not-linked`, which hands each branch's flow return back upstream. A
//! consumer that answers `EOS` or `FLUSHING` therefore stopped the output, and
//! with it the channel that feeds it: on an aux out the send queue fills and
//! blocks the channel's routing tee, so Main goes silent with nothing on the
//! bus. Each link that leaves a mixer output now goes through a
//! `StromBranchGuard` (`PipelineManager::guard_mixer_output_consumers`), named
//! for the consumer, which answers `OK` upstream, drops the input from then on
//! and posts one warning. The audio mixer's guards also contain `FLUSHING`.
//!
//! The mixer is built by the real `MixerBuilder` in a flow run by a real
//! `PipelineManager`. One `audiotestsrc` feeds channel 1. The failing consumer
//! is an `appsink` whose `new_sample` callback answers `EOS` (or `FLUSHING`)
//! after `PASS_FIRST` samples; nothing in the test looks for the guard. A
//! second consumer on Main, a queue and a `fakesink`, is watched: it must keep
//! receiving buffers that are not silent. Silence is checked by content, as a
//! stalled channel leaves the mixer sending silence, not nothing.
//!
//! The tests are meant to fail with the guards left out of `construction.rs`:
//! no warning from the consumer arrives, and the tone stops reaching Main.

use crate::common;
use crate::vision_mixer_input_format::{elem, link};

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::blocks::BlockBuilder;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::block::{BlockInstance, Position};
use strom_types::{Flow, PropertyValue as PV, StromEvent};
use tokio::sync::broadcast::error::TryRecvError;

/// Fewest non-silent buffers Main must deliver in `WINDOW`.
const MIN_LOUD_IN_WINDOW: u64 = 20;

/// Samples the failing consumer takes before it starts to refuse.
const PASS_FIRST: u64 = 5;

/// How long Main is watched after the failure was reported. Longer than the
/// aux send queues' default (about a second), which is what blocked a channel.
const WINDOW: Duration = Duration::from_secs(3);

/// How long a test waits for something that must happen.
const DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Output {
    Main,
    Monitor,
    Aux,
    /// The N-1 return of channel 2, which carries channel 1's tone (#1929).
    Return,
}

impl Output {
    fn pad(self) -> &'static str {
        match self {
            Output::Main => "main_out",
            Output::Monitor => "monitor_out",
            Output::Aux => "aux_out_1",
            Output::Return => "return_2",
        }
    }
}

#[derive(Clone, Copy)]
enum Failure {
    Eos,
    Flushing,
}

impl Failure {
    fn flow_error(self) -> gst::FlowError {
        match self {
            Failure::Eos => gst::FlowError::Eos,
            Failure::Flushing => gst::FlowError::Flushing,
        }
    }
}

#[derive(Default)]
struct Seen {
    warnings: Vec<(String, String)>,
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

/// Count the buffers that cross `pad`, and of them those with any non-zero
/// byte: the tone, not the silence a mixer sends for a channel it gave up on.
fn count_buffers(pad: &gst::Pad) -> (Arc<AtomicU64>, Arc<AtomicU64>) {
    let all = Arc::new(AtomicU64::new(0));
    let loud = Arc::new(AtomicU64::new(0));
    let (all_seen, loud_seen) = (Arc::clone(&all), Arc::clone(&loud));
    pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
        all_seen.fetch_add(1, Ordering::Relaxed);
        if let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data {
            if let Ok(map) = buffer.map_readable() {
                if map.iter().any(|byte| *byte != 0) {
                    loud_seen.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        gst::PadProbeReturn::Ok
    });
    (all, loud)
}

fn mixer_block(output: Output) -> BlockInstance {
    let mut properties: HashMap<String, PV> = [
        ("num_channels", PV::UInt(2)),
        ("num_aux_buses", PV::UInt(1)),
        ("num_groups", PV::UInt(0)),
        ("dsp_backend", PV::String("stromdsp".to_string())),
        ("ch1_aux1_level", PV::Float(1.0)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    if matches!(output, Output::Return) {
        properties.insert("ch2_return".to_string(), PV::Bool(true));
    }
    // The aux and return output pads exist only in the computed pads, as the API computes
    // them when it stores the flow.
    let computed_external_pads =
        strom::blocks::builtin::mixer::MixerBuilder.get_external_pads(&properties);
    BlockInstance {
        id: "mix".to_string(),
        block_definition_id: "builtin.mixer".to_string(),
        name: None,
        properties,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    }
}

/// A tone into channel 1. Main always has a watched consumer (`main_ok`, behind
/// a queue as a real consumer has one). `bad` is linked to `output`, directly,
/// so its own element answers the refusal.
fn containment_flow(output: Output) -> Flow {
    let mut flow = Flow::new("audio_mixer_out_containment");
    flow.blocks.push(mixer_block(output));
    flow.elements.push(elem(
        "tone",
        "audiotestsrc",
        vec![("is-live", PV::Bool(true))],
    ));
    link(&mut flow, "tone:src", "mix:input_1");

    flow.elements
        .push(elem("main_ok", "fakesink", vec![("sync", PV::Bool(false))]));
    flow.elements.push(elem("main_ok_q", "queue", vec![]));
    link(&mut flow, "main_ok_q:src", "main_ok:sink");
    link(&mut flow, "mix:main_out", "main_ok_q:sink");

    flow.elements.push(elem(
        "bad",
        "appsink",
        vec![("sync", PV::Bool(false)), ("async", PV::Bool(false))],
    ));
    link(&mut flow, &format!("mix:{}", output.pad()), "bad:sink");
    flow
}

fn run(output: Output, failure: Failure) {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(&["audiotestsrc", "fakesink", "queue", "tee", "appsink"]) {
        return;
    }

    // The bus watch is a glib signal watch: it only dispatches while a main
    // loop runs. The real app has one; a test does not.
    let main_loop = gst::glib::MainLoop::new(None, false);
    let thread = {
        let ml = main_loop.clone();
        std::thread::spawn(move || ml.run())
    };

    let events = EventBroadcaster::with_capacity(4096);
    let mut rx = events.subscribe();
    let flow = containment_flow(output);
    let manager = common::manager::build_with(&flow, events, std::env::temp_dir())
        .expect("build the flow with the audio mixer");
    let mut started = Started {
        manager,
        main_loop,
        thread: Some(thread),
    };

    let pipeline = started.manager.pipeline().clone();
    let error = failure.flow_error();
    let passed = AtomicU64::new(0);
    pipeline
        .by_name("bad")
        .and_then(|element| element.downcast::<gstreamer_app::AppSink>().ok())
        .expect("the failing consumer is an appsink")
        .set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let _ = sink.pull_sample();
                    if passed.fetch_add(1, Ordering::Relaxed) < PASS_FIRST {
                        Ok(gst::FlowSuccess::Ok)
                    } else {
                        Err(error)
                    }
                })
                .build(),
        );
    let main_pad = pipeline
        .by_name("main_ok")
        .and_then(|element| element.static_pad("sink"))
        .expect("main_ok has a sink pad");
    let (main_all, main_loud) = count_buffers(&main_pad);

    started.manager.start().expect("start the flow");

    // The consumer's guard reports the failure from a name that starts with the
    // consumer's id, never the mixer's.
    let mut seen = Seen::default();
    let deadline = Instant::now() + DEADLINE;
    while !seen.warnings.iter().any(|(src, _)| src.starts_with("bad:")) {
        assert!(
            Instant::now() < deadline,
            "no PipelineWarning from bad in {DEADLINE:?}; warnings: {:?}; errors: {:?}; \
             Main buffers so far: {}",
            seen.warnings,
            seen.errors,
            main_all.load(Ordering::Relaxed)
        );
        std::thread::sleep(Duration::from_millis(20));
        drain(&mut rx, &mut seen);
    }

    // The tone keeps reaching Main after it.
    let before = main_loud.load(Ordering::Relaxed);
    std::thread::sleep(WINDOW);
    drain(&mut rx, &mut seen);
    let loud = main_loud.load(Ordering::Relaxed) - before;
    assert!(
        loud >= MIN_LOUD_IN_WINDOW,
        "Main received {loud} non-silent buffers in {WINDOW:?} after the consumer failed \
         (at least {MIN_LOUD_IN_WINDOW}); warnings: {:?}; errors: {:?}",
        seen.warnings,
        seen.errors
    );

    // Exactly one warning, from the consumer's guard, marked contained.
    let own: Vec<usize> = seen
        .warnings
        .iter()
        .enumerate()
        .filter(|(_, (src, _))| src.starts_with("bad:"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        own.len(),
        1,
        "expected one warning, got {:?}",
        seen.warnings
    );
    assert_eq!(
        seen.contained[own[0]],
        Some(strom_types::ContainedFailure {
            block_id: "bad".to_string(),
            part: None,
        }),
        "the warning has the wrong contained field"
    );
    // Nothing is attributed to the mixer's block, and nothing failed the flow.
    assert!(
        !seen.warnings.iter().any(|(src, _)| src.starts_with("mix:")),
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
async fn a_consumer_returning_eos_on_main_does_not_silence_main() {
    run(Output::Main, Failure::Eos);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_returning_flushing_on_main_does_not_silence_main() {
    run(Output::Main, Failure::Flushing);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_returning_eos_on_monitor_does_not_silence_main() {
    run(Output::Monitor, Failure::Eos);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_returning_flushing_on_monitor_does_not_silence_main() {
    run(Output::Monitor, Failure::Flushing);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_returning_eos_on_aux_does_not_silence_main() {
    run(Output::Aux, Failure::Eos);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_returning_flushing_on_aux_does_not_silence_main() {
    run(Output::Aux, Failure::Flushing);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_returning_eos_on_a_return_does_not_silence_main() {
    run(Output::Return, Failure::Eos);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_consumer_returning_flushing_on_a_return_does_not_silence_main() {
    run(Output::Return, Failure::Flushing);
}
