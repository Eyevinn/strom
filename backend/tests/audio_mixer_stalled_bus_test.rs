//! A return or aux consumer of `builtin.mixer` that stops taking sound drops
//! only its own bus: Main, the other returns and the other aux keep their
//! level, and a warning names the bus that drops (#1992).
//!
//! The mixer is built by the real `MixerBuilder` in a flow run by a real
//! `PipelineManager`. The stalled consumer is `identity sleep-time=20000000 !
//! fakesink`. Every other output goes into an `appsink`.
//!
//! A target of its own: the warning is logged from the system clock's thread,
//! so catching it takes the process-wide `tracing` subscriber.

pub mod common;

use crate::common::bounded::run_bounded;

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::blocks::BlockBuilder;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::block::{BlockInstance, Position};
use strom_types::{Flow, PropertyValue as PV};

const ELEMENTS: &[&str] = &[
    "audiotestsrc",
    "capsfilter",
    "audiomixer",
    "volume",
    "valve",
    "tee",
    "queue",
    "level",
    "identity",
    "fakesink",
    "appsink",
];

/// Amplitude and frequency of the tone on each channel.
const TONES: [(f64, f64); 3] = [(0.2, 400.0), (0.14, 1100.0), (0.1, 2300.0)];

/// The outputs of the mixer under test, each with the channels it carries.
const OUTPUTS: [(&str, &[usize]); 6] = [
    ("main_out", &[1, 2, 3]),
    ("return_1", &[2, 3]),
    ("return_2", &[1, 3]),
    ("return_3", &[1, 2]),
    ("aux_out_1", &[1, 2, 3]),
    ("aux_out_2", &[1, 2, 3]),
];

/// How long after the start the measurement begins. A queue in front of a bus
/// holds 1 s, so by then a stalled consumer has filled it.
const WARMUP: Duration = Duration::from_secs(3);

/// The levels are measured in this many windows of `WINDOW`, 5 s in all.
const WINDOWS: u32 = 10;
const WINDOW: Duration = Duration::from_millis(500);

/// How long to wait for the drop warning. It is logged every 5 s.
const WARNING_DEADLINE: Duration = Duration::from_secs(15);

/// Everything logged at WARN and above in this process.
static LOG: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct LogCapture;

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        LOG.lock().unwrap().extend_from_slice(buf);
        // Also into the CI log, past libtest's capture.
        let _ = std::io::stderr().write_all(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn init() {
    gst::init().unwrap();
    common::init_static_plugins();
    static LOGGING: Once = Once::new();
    LOGGING.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(|| LogCapture)
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("set the subscriber");
    });
}

fn log_text() -> String {
    String::from_utf8_lossy(&LOG.lock().unwrap()).into_owned()
}

/// The start of the drop warning of `bus` on the mixer `block`.
fn warning_of(block: &str, bus: &str) -> String {
    format!("Audio mixer {block}: {bus} is not taking sound")
}

fn elem(id: &str, element_type: &str, properties: Vec<(&str, PV)>) -> strom_types::Element {
    strom_types::Element {
        id: id.to_string(),
        element_type: element_type.to_string(),
        properties: properties
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    }
}

fn link(flow: &mut Flow, from: &str, to: &str) {
    flow.links.push(strom_types::Link {
        from: from.to_string(),
        to: to.to_string(),
    });
}

/// A mixer `block` with `channels` live tones, a return per channel and two aux
/// buses that every channel sends to. The outputs are left unlinked.
fn mixer_flow(block: &str, tones: &[(f64, f64)]) -> Flow {
    let mut properties: HashMap<String, PV> = HashMap::from([
        ("num_channels".to_string(), PV::UInt(tones.len() as u64)),
        ("num_aux_buses".to_string(), PV::UInt(2)),
    ]);
    for channel in 1..=tones.len() {
        properties.insert(format!("ch{channel}_return"), PV::Bool(true));
        for aux in 1..=2 {
            properties.insert(format!("ch{channel}_aux{aux}_level"), PV::Float(1.0));
        }
    }
    let computed_external_pads =
        strom::blocks::builtin::mixer::MixerBuilder.get_external_pads(&properties);
    let mut flow = Flow::new("audio_mixer_stalled_bus");
    flow.blocks.push(BlockInstance {
        id: block.to_string(),
        block_definition_id: "builtin.mixer".to_string(),
        name: None,
        properties,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    });
    for (index, (amplitude, frequency)) in tones.iter().enumerate() {
        let channel = index + 1;
        flow.elements.push(elem(
            &format!("tone{channel}"),
            "audiotestsrc",
            vec![
                ("is-live", PV::Bool(true)),
                ("volume", PV::Float(*amplitude)),
                ("freq", PV::Float(*frequency)),
            ],
        ));
        // Stereo, so that the pan stage passes the tone at its own level.
        flow.elements.push(elem(
            &format!("caps{channel}"),
            "capsfilter",
            vec![(
                "caps",
                PV::String("audio/x-raw,rate=48000,channels=2".to_string()),
            )],
        ));
        link(
            &mut flow,
            &format!("tone{channel}:src"),
            &format!("caps{channel}:sink"),
        );
        link(
            &mut flow,
            &format!("caps{channel}:src"),
            &format!("{block}:input_{channel}"),
        );
    }
    flow
}

fn consumer(flow: &mut Flow, block: &str, output: &str, element_type: &str) {
    flow.elements.push(elem(
        output,
        element_type,
        vec![("sync", PV::Bool(false)), ("async", PV::Bool(false))],
    ));
    link(
        flow,
        &format!("{block}:{output}"),
        &format!("{output}:sink"),
    );
}

/// A started flow. Stops it and the main loop when dropped, also on a failed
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

impl Started {
    fn build(flow: &Flow) -> Self {
        let main_loop = gst::glib::MainLoop::new(None, false);
        let thread = {
            let main_loop = main_loop.clone();
            std::thread::spawn(move || main_loop.run())
        };
        let manager = common::manager::build_with(
            flow,
            EventBroadcaster::with_capacity(4096),
            std::env::temp_dir(),
        )
        .expect("build the flow with the audio mixer");
        Started {
            manager,
            main_loop,
            thread: Some(thread),
        }
    }

    fn element(&self, name: &str) -> gst::Element {
        self.manager
            .pipeline()
            .by_name(name)
            .unwrap_or_else(|| panic!("no element {name}"))
    }
}

/// What an appsink has seen since the last reset.
#[derive(Clone, Copy, Default)]
struct Counts {
    squares: f64,
    samples: u64,
    /// Samples that are exactly zero.
    zeros: u64,
    /// Buffers flagged as GAP.
    gap_buffers: u64,
}

impl Counts {
    fn db(&self) -> f64 {
        10.0 * (self.squares / self.samples.max(1) as f64).log10()
    }
}

type Meter = Arc<Mutex<Counts>>;

fn meter(started: &Started, name: &str) -> Meter {
    let meter = Meter::default();
    let seen = Arc::clone(&meter);
    let sink = started
        .element(name)
        .downcast::<gstreamer_app::AppSink>()
        .expect("a measured consumer is an appsink");
    sink.set_caps(Some(
        &gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .build(),
    ));
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                let mut seen = seen.lock().unwrap();
                if buffer.flags().contains(gst::BufferFlags::GAP) {
                    seen.gap_buffers += 1;
                }
                for bytes in map.as_slice().as_chunks::<4>().0 {
                    let value = f64::from(f32::from_le_bytes(*bytes));
                    seen.squares += value * value;
                    seen.samples += 1;
                    seen.zeros += u64::from(value == 0.0);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    meter
}

/// The level of the sum of the tones of `channels` (1-based), in dB.
fn sum_db(channels: &[usize]) -> f64 {
    let mean_square: f64 = channels
        .iter()
        .map(|channel| TONES[channel - 1].0.powi(2) / 2.0)
        .sum();
    10.0 * mean_square.log10()
}

/// Run the mixer `block` with the consumer of the output `stalled` stalled, and
/// check every other output and the warning.
fn assert_only_the_stalled_bus_drops(block: &'static str, stalled: &'static str) {
    init();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    run_bounded(move |progress| {
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        let _runtime = runtime.enter();

        let mut flow = mixer_flow(block, &TONES);
        for (output, _) in OUTPUTS {
            if output != stalled {
                consumer(&mut flow, block, output, "appsink");
            }
        }
        flow.elements.push(elem(
            "stall",
            "identity",
            vec![("sleep-time", PV::UInt(20_000_000))],
        ));
        flow.elements.push(elem(
            "stalled",
            "fakesink",
            vec![("sync", PV::Bool(false)), ("async", PV::Bool(false))],
        ));
        link(&mut flow, &format!("{block}:{stalled}"), "stall:sink");
        link(&mut flow, "stall:src", "stalled:sink");

        progress.at("build the flow");
        let mut started = Started::build(&flow);
        let measured: Vec<(&str, &[usize], Meter)> = OUTPUTS
            .iter()
            .filter(|(output, _)| *output != stalled)
            .map(|(output, channels)| (*output, *channels, meter(&started, output)))
            .collect();
        // Shows that the consumer did stall: nothing gets past the `identity`.
        let past_stall = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&past_stall);
        started
            .element("stalled")
            .static_pad("sink")
            .expect("fakesink has a sink pad")
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                seen.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });

        progress.at("start the flow");
        started.manager.start().expect("start the flow");
        std::thread::sleep(WARMUP);

        progress.at("measure the other outputs");
        let mut totals = vec![Counts::default(); measured.len()];
        let mut failures = Vec::new();
        for window in 0..WINDOWS {
            for (_, _, meter) in &measured {
                *meter.lock().unwrap() = Counts::default();
            }
            let window_start = Instant::now();
            std::thread::sleep(WINDOW);
            let wall = window_start.elapsed();
            // All read before any line is written, so writing does not lengthen
            // the window of a later output.
            let snapshot: Vec<Counts> = measured
                .iter()
                .map(|(_, _, meter)| *meter.lock().unwrap())
                .collect();
            let outputs = measured.iter().zip(&snapshot).zip(&mut totals);
            for (((output, channels, _), counts), total) in outputs {
                let _ = writeln!(
                    std::io::stderr(),
                    "stalled {stalled}: window {window}: {output}: {:.2} dB, {} samples, \
                     {} exact zeros, {} GAP buffers, window {:.1} ms",
                    counts.db(),
                    counts.samples,
                    counts.zeros,
                    counts.gap_buffers,
                    wall.as_secs_f64() * 1000.0
                );
                total.squares += counts.squares;
                total.samples += counts.samples;
                // Wide, for a busy runner: the total below is the tight one.
                if counts.samples == 0 || (counts.db() - sum_db(channels)).abs() > 1.0 {
                    failures.push(format!(
                        "{output}, window {window}: {:.2} dB over {} samples, expected {:.2} dB",
                        counts.db(),
                        counts.samples,
                        sum_db(channels)
                    ));
                }
            }
        }
        // Stereo at 48 kHz.
        let expected_samples = (WINDOW * WINDOWS).as_secs() * 48_000 * 2;
        for ((output, channels, _), total) in measured.iter().zip(&totals) {
            let line = format!(
                "stalled {stalled}: {output}: {:.2} dB (expected {:.2}), {} of {expected_samples} \
                 samples",
                total.db(),
                sum_db(channels),
                total.samples
            );
            let _ = writeln!(std::io::stderr(), "{line}");
            if total.samples < expected_samples * 8 / 10
                || (total.db() - sum_db(channels)).abs() > 0.2
            {
                failures.push(line);
            }
        }
        assert!(
            failures.is_empty(),
            "with {stalled} stalled the other outputs did not keep their level: {failures:#?}"
        );
        assert_eq!(
            past_stall.load(Ordering::Relaxed),
            0,
            "{stalled}: the consumer did not stall for the whole measurement"
        );

        progress.at("wait for the drop warning");
        let warning = warning_of(block, stalled);
        let deadline = Instant::now() + WARNING_DEADLINE;
        while !log_text().contains(&warning) {
            assert!(Instant::now() < deadline, "no warning \"{warning}\"");
            std::thread::sleep(Duration::from_millis(100));
        }
        let log = log_text();
        for (output, _) in OUTPUTS {
            assert!(
                output == stalled || !log.contains(&warning_of(block, output)),
                "{output} is reported as dropping, but {stalled} is the stalled one"
            );
        }
        progress.at("stop the flow");
    });
}

#[test]
#[serial_test::serial]
fn a_stalled_return_consumer_does_not_silence_the_other_buses() {
    assert_only_the_stalled_bus_drops("ret", "return_1");
}

#[test]
#[serial_test::serial]
fn a_stalled_aux_consumer_does_not_silence_the_other_buses() {
    assert_only_the_stalled_bus_drops("aux", "aux_out_1");
}

/// CPU time of a healthy mixer with 8 channels, 8 returns and 2 aux buses, to
/// compare a run with another revision's. Reported, not bounded. It also checks
/// that a mixer whose consumers all keep up drops nothing.
#[cfg(target_os = "linux")]
#[test]
#[serial_test::serial]
fn report_the_cpu_of_a_healthy_mixer_with_returns_and_aux() {
    const MEASURE: Duration = Duration::from_secs(5);
    /// Linux reports process times in ticks of 10 ms.
    const TICKS_PER_SECOND: f64 = 100.0;

    fn process_ticks() -> u64 {
        let stat = std::fs::read_to_string("/proc/self/stat").expect("/proc/self/stat");
        // utime and stime are the 14th and 15th fields; the 2nd, the process
        // name, may hold spaces.
        let mut fields = stat
            .rsplit_once(')')
            .expect("a process name")
            .1
            .split_whitespace()
            .skip(11);
        let mut next = || -> u64 {
            fields
                .next()
                .and_then(|field| field.parse().ok())
                .expect("a tick count")
        };
        next() + next()
    }

    init();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    run_bounded(|progress| {
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        let _runtime = runtime.enter();

        let mut flow = mixer_flow("cpu", &[(0.02, 440.0); 8]);
        let outputs: Vec<String> = ["main_out", "aux_out_1", "aux_out_2"]
            .into_iter()
            .map(str::to_string)
            .chain((1..=8).map(|channel| format!("return_{channel}")))
            .collect();
        for output in &outputs {
            consumer(&mut flow, "cpu", output, "fakesink");
        }
        progress.at("build the flow");
        let mut started = Started::build(&flow);
        progress.at("start the flow");
        started.manager.start().expect("start the flow");
        std::thread::sleep(Duration::from_secs(2));

        progress.at("measure");
        for run in 1..=3 {
            let before = process_ticks();
            let start = Instant::now();
            std::thread::sleep(MEASURE);
            let ticks = process_ticks() - before;
            let cpu = ticks as f64 / TICKS_PER_SECOND / start.elapsed().as_secs_f64();
            let _ = writeln!(
                std::io::stderr(),
                "stalled bus CPU: healthy mixer, run {run}: {:.1} % of one core",
                cpu * 100.0
            );
        }
        assert!(
            !log_text().contains("Audio mixer cpu: "),
            "a mixer whose consumers keep up reported drops"
        );
        progress.at("stop the flow");
    });
}
