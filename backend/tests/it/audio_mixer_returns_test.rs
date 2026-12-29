//! N-1 returns on `builtin.mixer` (#1929): `return_N` carries the channels on
//! programme without channel N.
//!
//! The mixer is built by the real `MixerBuilder` in a flow run by a real
//! `PipelineManager`. Three sine tones of different levels and frequencies
//! feed three channels, each with a return into an `appsink`. The RMS of a sum
//! of such tones is the root of the sum of their mean squares, so each set of
//! channels has a level of its own. Routing is changed on the running flow
//! through the elements the block definition maps each property to.
//!
//! Each step writes what its last window measured to stderr, at the returns
//! and at the channels' inputs (#1958).
//!
//! A return consumer that ends is covered by
//! `audio_mixer_output_containment_test`.

use crate::audio_mixer_ramp_diag;
use crate::common;
use crate::common::bounded::run_bounded;
use crate::vision_mixer_input_format::{elem, link};

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::blocks::BlockBuilder;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::block::{BlockInstance, ExposedProperty, Position};
use strom_types::mixer::DEFAULT_LIMITER_LOOKAHEAD;
use strom_types::{Flow, PropertyValue as PV};

/// Amplitude and frequency of the tone on each channel.
const TONES: [(f64, f64); 3] = [(0.2, 400.0), (0.14, 1100.0), (0.1, 2300.0)];

/// How far a return's level may be from the expected sum. The closest two
/// sums the steps below tell apart are 0.67 dB from each other.
const TOLERANCE_DB: f64 = 0.2;

/// How long one level measurement takes.
const WINDOW: Duration = Duration::from_millis(300);

/// How long to wait before a measurement that expects no change, so that a
/// change that must not happen has reached the consumers by then.
const SETTLE: Duration = Duration::from_secs(1);

/// How long a test waits for something that must happen.
const DEADLINE: Duration = Duration::from_secs(30);

const ELEMENTS: &[&str] = &[
    "audiotestsrc",
    "capsfilter",
    "audiomixer",
    "volume",
    "tee",
    "queue",
    "appsink",
];

/// What one pad or appsink has seen since the last reset.
#[derive(Clone, Copy, Default)]
struct Counts {
    squares: f64,
    samples: u64,
    /// Samples that are exactly 0.0.
    zeros: u64,
    /// Buffers flagged `GAP`.
    gaps: u64,
    /// The sample format of the last buffer at an input.
    format: &'static str,
}

impl Counts {
    fn add(&mut self, value: f64) {
        self.squares += value * value;
        self.samples += 1;
        self.zeros += u64::from(value == 0.0);
    }

    fn db(&self) -> f64 {
        10.0 * (self.squares / self.samples.max(1) as f64).log10()
    }
}

type Meter = Arc<Mutex<Counts>>;

/// The returns as their consumers get them, and the channels as they leave the
/// test's own `caps{n}`, both in channel order.
struct Meters {
    returns: [Meter; 3],
    inputs: [Meter; 3],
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

fn properties(pairs: &[(&str, PV)]) -> HashMap<String, PV> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

fn returns_flow() -> Flow {
    let properties = properties(&[
        ("num_channels", PV::UInt(3)),
        ("num_groups", PV::UInt(1)),
        ("dsp_backend", PV::String("stromdsp".to_string())),
        ("ch1_return", PV::Bool(true)),
        ("ch2_return", PV::Bool(true)),
        ("ch3_return", PV::Bool(true)),
        // Channel 2 is on programme through a group only, and the group fader
        // must not reach the returns.
        ("ch2_to_main", PV::Bool(false)),
        ("ch2_to_grp1", PV::Bool(true)),
        ("group1_fader", PV::Float(0.25)),
    ]);
    let computed_external_pads =
        strom::blocks::builtin::mixer::MixerBuilder.get_external_pads(&properties);
    let mut flow = Flow::new("audio_mixer_returns");
    flow.blocks.push(BlockInstance {
        id: "mix".to_string(),
        block_definition_id: "builtin.mixer".to_string(),
        name: None,
        properties,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    });
    for (index, (amplitude, frequency)) in TONES.iter().enumerate() {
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
        flow.elements.push(elem(
            &format!("ret{channel}"),
            "appsink",
            vec![("sync", PV::Bool(false)), ("async", PV::Bool(false))],
        ));
        link(
            &mut flow,
            &format!("tone{channel}:src"),
            &format!("caps{channel}:sink"),
        );
        link(
            &mut flow,
            &format!("caps{channel}:src"),
            &format!("mix:input_{channel}"),
        );
        link(
            &mut flow,
            &format!("mix:return_{channel}"),
            &format!("ret{channel}:sink"),
        );
    }
    flow
}

fn meter(pipeline: &gst::Pipeline, name: &str) -> Meter {
    let meter = Meter::default();
    let seen = Arc::clone(&meter);
    pipeline
        .by_name(name)
        .and_then(|element| element.downcast::<gstreamer_app::AppSink>().ok())
        .expect("a return consumer is an appsink")
        .set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let format = sample
                        .caps()
                        .and_then(|caps| caps.structure(0))
                        .and_then(|s| s.get::<String>("format").ok());
                    if format.as_deref() != Some("F32LE") {
                        return Err(gst::FlowError::NotNegotiated);
                    }
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let mut seen = seen.lock().unwrap();
                    seen.gaps += u64::from(buffer.flags().contains(gst::BufferFlags::GAP));
                    for bytes in map.as_slice().as_chunks::<4>().0 {
                        seen.add(f64::from(f32::from_le_bytes(*bytes)));
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    meter
}

/// Count what leaves the src pad of the element `name`. The format there is
/// whatever negotiation picks; one not read here counts no samples.
fn input_meter(pipeline: &gst::Pipeline, name: &str) -> Meter {
    let meter = Meter::default();
    let seen = Arc::clone(&meter);
    pipeline
        .by_name(name)
        .and_then(|element| element.static_pad("src"))
        .expect("a channel's capsfilter has a src pad")
        .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data else {
                return gst::PadProbeReturn::Ok;
            };
            let (Ok(map), Ok(mut seen)) = (buffer.map_readable(), seen.lock()) else {
                return gst::PadProbeReturn::Ok;
            };
            seen.gaps += u64::from(buffer.flags().contains(gst::BufferFlags::GAP));
            let data = map.as_slice();
            let caps = pad.current_caps();
            let format = caps
                .as_ref()
                .and_then(|caps| caps.structure(0))
                .and_then(|s| s.get::<&str>("format").ok());
            match format {
                Some("S16LE") => {
                    seen.format = "S16LE";
                    for bytes in data.as_chunks::<2>().0 {
                        seen.add(f64::from(i16::from_le_bytes(*bytes)) / 32768.0);
                    }
                }
                Some("S32LE") => {
                    seen.format = "S32LE";
                    for bytes in data.as_chunks::<4>().0 {
                        seen.add(f64::from(i32::from_le_bytes(*bytes)) / 2_147_483_648.0);
                    }
                }
                Some("F32LE") => {
                    seen.format = "F32LE";
                    for bytes in data.as_chunks::<4>().0 {
                        seen.add(f64::from(f32::from_le_bytes(*bytes)));
                    }
                }
                Some("F64LE") => {
                    seen.format = "F64LE";
                    for bytes in data.as_chunks::<8>().0 {
                        seen.add(f64::from_le_bytes(*bytes));
                    }
                }
                _ => seen.format = "a format not read",
            }
            gst::PadProbeReturn::Ok
        });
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

/// Write what a step's last window measured. Stderr reaches the CI log of a
/// passing test.
fn report_step(
    step: &str,
    outcome: &str,
    windows: u32,
    window: Duration,
    returns: &[Counts; 3],
    expected: [&[usize]; 3],
    inputs: &[Counts; 3],
) {
    use std::io::Write;

    let measured = |counts: &Counts, channels: &[usize]| {
        format!(
            "{:.2} dB (expected {:.2}), {} samples, {} zero, {} GAP buffers",
            counts.db(),
            sum_db(channels),
            counts.samples,
            counts.zeros,
            counts.gaps
        )
    };
    let mut line = format!(
        "mixer returns diag: step \"{step}\", {outcome}, window {windows} of {} ms",
        window.as_millis()
    );
    for (index, (counts, channels)) in returns.iter().zip(expected).enumerate() {
        line += &format!("; return {}: {}", index + 1, measured(counts, channels));
    }
    for (index, counts) in inputs.iter().enumerate() {
        let channel = index + 1;
        line += &format!(
            "; input {channel} ({}): {}",
            counts.format,
            measured(counts, &[channel])
        );
    }
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// Wait until every return holds the sum of its channels in `expected` for two
/// windows in a row.
fn wait_for_sums(meters: &Meters, expected: [&[usize]; 3], step: &str) {
    let deadline = Instant::now() + DEADLINE;
    let mut matched = 0;
    let mut windows = 0;
    while matched < 2 {
        let window_start = Instant::now();
        for meter in meters.returns.iter().chain(&meters.inputs) {
            *meter.lock().unwrap() = Counts::default();
        }
        std::thread::sleep(WINDOW);
        let window = window_start.elapsed();
        windows += 1;
        let read = |meter: &Meter| *meter.lock().unwrap();
        let returns = meters.returns.each_ref().map(read);
        let inputs = meters.inputs.each_ref().map(read);
        let levels: Vec<(f64, u64)> = returns
            .iter()
            .map(|counts| (counts.db(), counts.samples))
            .collect();
        let all = levels
            .iter()
            .zip(expected)
            .all(|((db, samples), channels)| {
                *samples > 0 && (db - sum_db(channels)).abs() < TOLERANCE_DB
            });
        matched = if all { matched + 1 } else { 0 };
        let now = Instant::now();
        if matched >= 2 || now >= deadline {
            let outcome = if now < deadline {
                "matched"
            } else {
                "deadline"
            };
            report_step(step, outcome, windows, window, &returns, expected, &inputs);
        }
        assert!(
            now < deadline,
            "{step}: returns did not reach the expected sums {:?} dB; (dB, samples): {levels:?}",
            expected.map(sum_db)
        );
    }
}

/// Write the block property `name` on the running flow, on the element the
/// block definition maps it to.
fn set(manager: &PipelineManager, name: &str, on: bool) {
    write_property(manager, name, PV::Bool(on));
}

/// The mixer block's definition of the property `name`.
fn mixer_property(name: &str) -> ExposedProperty {
    strom::blocks::builtin::mixer::get_blocks()
        .remove(0)
        .exposed_properties
        .into_iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("the mixer has no property {name}"))
}

/// `set` for any value. A `bool_to_volume` property takes a `Bool`.
fn write_property(manager: &PipelineManager, name: &str, value: PV) {
    let property = mixer_property(name);
    let value = match (property.mapping.transform.as_deref(), value) {
        (Some("bool_to_volume"), PV::Bool(on)) => PV::Float(if on { 1.0 } else { 0.0 }),
        (_, value) => value,
    };
    manager
        .update_element_property(
            &format!("mix:{}", property.mapping.element_id),
            &property.mapping.property_name,
            &value,
            None,
        )
        .unwrap_or_else(|e| panic!("write {name}: {e}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_return_holds_the_programme_without_its_own_channel() {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(ELEMENTS) {
        return;
    }

    let main_loop = gst::glib::MainLoop::new(None, false);
    let thread = {
        let ml = main_loop.clone();
        std::thread::spawn(move || ml.run())
    };
    let manager = common::manager::build_with(
        &returns_flow(),
        EventBroadcaster::with_capacity(4096),
        std::env::temp_dir(),
    )
    .expect("build the flow with returns");
    let mut started = Started {
        manager,
        main_loop,
        thread: Some(thread),
    };
    let pipeline = started.manager.pipeline().clone();
    let meters = Meters {
        returns: [
            meter(&pipeline, "ret1"),
            meter(&pipeline, "ret2"),
            meter(&pipeline, "ret3"),
        ],
        inputs: [
            input_meter(&pipeline, "caps1"),
            input_meter(&pipeline, "caps2"),
            input_meter(&pipeline, "caps3"),
        ],
    };
    // `start` changes state with no timeout of its own, and spawns tasks.
    let runtime = tokio::runtime::Handle::current();
    let started = run_bounded(move |progress| {
        let _runtime = runtime.enter();
        progress.at("start the flow");
        started.manager.start().expect("start the flow");
        started
    });
    let manager = &started.manager;

    wait_for_sums(&meters, [&[2, 3], &[1, 3], &[1, 2]], "at start");

    set(manager, "ch1_return_include_own", true);
    wait_for_sums(&meters, [&[1, 2, 3], &[1, 3], &[1, 2]], "own channel in");

    set(manager, "ch1_return_include_own", false);
    wait_for_sums(&meters, [&[2, 3], &[1, 3], &[1, 2]], "own channel out");

    set(manager, "ch2_to_grp1", false);
    wait_for_sums(&meters, [&[3], &[1, 3], &[1]], "channel 2 off programme");

    set(manager, "ch2_to_main", true);
    wait_for_sums(&meters, [&[2, 3], &[1, 3], &[1, 2]], "channel 2 on Main");

    // With two routes open, closing either one leaves the channel on
    // programme. The sums must stay as they are, so give a wrong change time
    // to arrive before measuring.
    set(manager, "ch2_to_grp1", true);
    set(manager, "ch2_to_main", false);
    std::thread::sleep(SETTLE);
    wait_for_sums(
        &meters,
        [&[2, 3], &[1, 3], &[1, 2]],
        "Main closed, group open",
    );

    set(manager, "ch2_to_main", true);
    set(manager, "ch2_to_grp1", false);
    std::thread::sleep(SETTLE);
    wait_for_sums(
        &meters,
        [&[2, 3], &[1, 3], &[1, 2]],
        "group closed, Main open",
    );

    set(manager, "ch2_to_main", false);
    wait_for_sums(&meters, [&[3], &[1, 3], &[1]], "channel 2 off Main");

    set(manager, "ch2_to_main", true);
    wait_for_sums(
        &meters,
        [&[2, 3], &[1, 3], &[1, 2]],
        "channel 2 back on Main",
    );

    set(manager, "ch3_mute", true);
    wait_for_sums(&meters, [&[2], &[1], &[1, 2]], "channel 3 muted");
}

/// Tones for the step measurement: low frequencies, so that a tone itself
/// changes its slope very little, and most of the level on channel 3, which is
/// the one switched. Their peaks add up to 0.65, below the -3 dB (0.708)
/// limiter on Main and the returns, so limiting hides no level change.
const STEP_TONES: [(f64, f64); 3] = [(0.05, 300.0), (0.25, 200.0), (0.35, 100.0)];

/// The largest second difference that is not a step. The tones give less than
/// 0.0005, and the corner of a 20 ms ramp of the loudest one about 0.0004.
const MAX_SECOND_DIFFERENCE: f32 = 0.01;

/// The left channel of everything a consumer got, where in it the buffers
/// flagged `GAP` are, and the sample each buffer starts at with its stream time.
type Recorded = (Vec<f32>, Vec<Range<usize>>, Vec<(usize, gst::ClockTime)>);
type Recording = Arc<Mutex<Recorded>>;

fn record(pipeline: &gst::Pipeline, name: &str) -> Recording {
    let recording = Recording::default();
    let seen = Arc::clone(&recording);
    pipeline
        .by_name(name)
        .and_then(|element| element.downcast::<gstreamer_app::AppSink>().ok())
        .expect("a consumer is an appsink")
        .set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let format = sample
                        .caps()
                        .and_then(|caps| caps.structure(0))
                        .and_then(|s| s.get::<String>("format").ok());
                    if format.as_deref() != Some("F32LE") {
                        return Err(gst::FlowError::NotNegotiated);
                    }
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                    let time = sample
                        .segment()
                        .and_then(|segment| segment.downcast_ref::<gst::ClockTime>())
                        .and_then(|segment| segment.to_stream_time(buffer.pts()));
                    let mut seen = seen.lock().unwrap();
                    let (samples, gaps, times) = &mut *seen;
                    let start = samples.len();
                    if let Some(time) = time {
                        times.push((start, time));
                    }
                    for frame in map.as_slice().as_chunks::<8>().0 {
                        samples.push(f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]));
                    }
                    if buffer.flags().contains(gst::BufferFlags::GAP) {
                        gaps.push(start..samples.len());
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    recording
}

/// The second difference at the middle one of three samples.
fn second_difference(w: &[f32]) -> f32 {
    (w[2] - 2.0 * w[1] + w[0]).abs()
}

fn largest_second_difference(samples: &[f32]) -> f32 {
    samples
        .windows(3)
        .map(second_difference)
        .fold(0.0, f32::max)
}

/// The start and length of the longest run of samples that are exactly 0.0,
/// the first of them if several are as long.
fn longest_zero_run(samples: &[f32]) -> Option<(usize, usize)> {
    let mut longest: Option<(usize, usize)> = None;
    let mut start = 0;
    for run in samples.split(|sample| *sample != 0.0) {
        if !run.is_empty() && longest.is_none_or(|(_, length)| run.len() > length) {
            longest = Some((start, run.len()));
        }
        // The run and the one sample that ended it.
        start += run.len() + 1;
    }
    longest
}

/// The stream time of the sample at `index`, in ms, counted from the start of
/// the buffer that holds it.
fn stream_ms(times: &[(usize, gst::ClockTime)], index: usize) -> Option<f64> {
    let (start, time) = times.iter().rev().find(|(start, _)| *start <= index)?;
    Some(time.nseconds() as f64 / 1e6 + (index - start) as f64 / 48.0)
}

/// Where in the whole recording of one write the largest second difference and
/// the longest run of zeros are (#2015). `written` is how many samples the
/// recording held when the write was made; times "from the write" are counted
/// from there. The stream time of the largest second difference has `delay`
/// subtracted, for an output that holds its audio back and keeps the timestamps.
fn describe_recording(
    (samples, gaps, times): &Recorded,
    written: usize,
    delay: gst::ClockTime,
) -> String {
    let ms = |index: usize| (index as f64 - written as f64) / 48.0;
    let largest = largest_second_difference(samples);
    let at = samples
        .windows(3)
        .position(|w| second_difference(w) == largest)
        .map_or(0, |first| first + 1);
    let zeros = match longest_zero_run(samples) {
        Some((start, length)) => format!(
            "longest zero run {length} samples from sample {start} ({:.1} ms from the write)",
            ms(start)
        ),
        None => "no zero samples".to_string(),
    };
    let stream_time = match stream_ms(times, at) {
        Some(time) => format!("{:.2} ms", time - delay.nseconds() as f64 / 1e6),
        None => "unknown".to_string(),
    };
    format!(
        "{} samples, written at sample {written}, \
         largest second difference {largest:.4} at sample {at} \
         ({:.1} ms from the write, stream time {stream_time}), \
         {zeros}, {} GAP buffers",
        samples.len(),
        ms(at),
        gaps.len()
    )
}

fn rms_db(samples: &[f32]) -> f32 {
    let squares: f32 = samples.iter().map(|s| s * s).sum();
    10.0 * (squares / samples.len().max(1) as f32).log10()
}

/// The consumers a step measurement records, in the order of its results.
const OUTPUTS: [&str; 2] = ["Main", "return 1"];

/// Write what the two level windows of one write hold in each of `OUTPUTS`,
/// counted as `Meter` counts, on the recorded left channel, and what
/// `describe_recording` finds in the whole of Main's and of the group 1 bus's.
/// `written` is for Main and the group bus, and `position` is that of the group
/// 1 `volume` just before the write.
fn report_write(
    name: &str,
    value: &PV,
    offset: Duration,
    recorded: &[Recorded; 2],
    group: &Recorded,
    written: [usize; 2],
    position: Option<gst::ClockTime>,
) {
    use std::io::Write;

    let mut line = format!(
        "mixer returns step diag: {name} {value:?}, offset {} us",
        offset.as_micros()
    );
    for (output, (samples, gaps, _)) in OUTPUTS.iter().zip(recorded) {
        let measured = |window: Range<usize>| {
            let mut counts = Counts::default();
            for sample in &samples[window.clone()] {
                counts.add(f64::from(*sample));
            }
            counts.gaps = gaps
                .iter()
                .filter(|gap| gap.start < window.end && window.start < gap.end)
                .count() as u64;
            format!(
                "{:.2} dB, {} samples, {} zero, {} GAP buffers",
                counts.db(),
                counts.samples,
                counts.zeros,
                counts.gaps
            )
        };
        let length = samples.len();
        line += &format!(
            "; {output}: before {}; after {}",
            measured(0..length.min(9600)),
            measured(length.saturating_sub(9600)..length)
        );
    }
    // The limiter on Main delays the audio by its lookahead and passes the
    // timestamps through.
    let lookahead = gst::ClockTime::from_useconds((DEFAULT_LIMITER_LOOKAHEAD * 1000.0) as u64);
    line += &format!(
        "; Main, whole recording: {}",
        describe_recording(&recorded[0], written[0], lookahead)
    );
    let position = match position {
        Some(time) => format!("{:.2} ms", time.nseconds() as f64 / 1e6),
        None => "unknown".to_string(),
    };
    line += "; group0_volume position before the write: stream time ";
    line += &position;
    line += &format!(
        "; group 1 bus, whole recording: {}",
        describe_recording(group, written[1], gst::ClockTime::ZERO)
    );
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// What one pad has seen since the last reset, for the diagnostic of #2019.
#[derive(Clone, Copy, Default)]
struct Arrived {
    buffers: u64,
    /// Buffers flagged `GAP`.
    gaps: u64,
    /// The largest age of a buffer's first sample when the buffer reached the
    /// pad: the pipeline's running time less the buffer's.
    oldest_ms: Option<f64>,
    longest_ms: f64,
}

type Arrivals = Vec<(String, Arc<Mutex<Arrived>>)>;

/// The mixers whose inputs are timed: Main, the group 1 bus and return 1.
const TIMED_MIXERS: [&str; 3] = ["mix:audiomixer", "mix:group0_mixer", "mix:return_mixer_0"];

/// Note how late each buffer is on `pad`. A probe, because nothing but the pad
/// sees when a buffer reaches it.
fn time_arrivals(pad: &gst::Pad) -> Arc<Mutex<Arrived>> {
    let arrived = Arc::new(Mutex::new(Arrived::default()));
    let seen = Arc::clone(&arrived);
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let now = pad
            .parent_element()
            .and_then(|element| element.current_running_time());
        let running_time = pad
            .sticky_event::<gst::event::Segment>(0)
            .and_then(|event| {
                event
                    .segment()
                    .downcast_ref::<gst::ClockTime>()
                    .and_then(|segment| segment.to_running_time(buffer.pts()))
            });
        let Ok(mut seen) = seen.lock() else {
            return gst::PadProbeReturn::Ok;
        };
        seen.buffers += 1;
        seen.gaps += u64::from(buffer.flags().contains(gst::BufferFlags::GAP));
        if let Some(duration) = buffer.duration() {
            seen.longest_ms = seen.longest_ms.max(duration.nseconds() as f64 / 1e6);
        }
        if let (Some(now), Some(running_time)) = (now, running_time) {
            let age = (now.nseconds() as f64 - running_time.nseconds() as f64) / 1e6;
            seen.oldest_ms = Some(seen.oldest_ms.map_or(age, |oldest| oldest.max(age)));
        }
        gst::PadProbeReturn::Ok
    });
    arrived
}

/// The channels' sources as they leave `caps{n}`, and every input of
/// `TIMED_MIXERS`.
fn arrivals(pipeline: &gst::Pipeline) -> Arrivals {
    let element = |name: &str| pipeline.by_name(name);
    let mut pads = Vec::new();
    for name in ["caps1", "caps2", "caps3"] {
        if let Some(pad) = element(name).and_then(|element| element.static_pad("src")) {
            pads.push((format!("{name}:src"), pad));
        }
    }
    for name in TIMED_MIXERS {
        let Some(mixer) = element(name) else {
            continue;
        };
        for pad in mixer.sink_pads() {
            let from = pad
                .peer()
                .and_then(|peer| peer.parent_element())
                .map_or_else(String::new, |element| element.name().to_string());
            pads.push((format!("{name}:{} from {from}", pad.name()), pad));
        }
    }
    pads.into_iter()
        .map(|(label, pad)| (label, time_arrivals(&pad)))
        .collect()
}

/// Write what `arrivals` saw around one write, and the latency each of
/// `TIMED_MIXERS` answers with.
fn report_arrivals(name: &str, offset: Duration, pipeline: &gst::Pipeline, arrivals: &Arrivals) {
    use std::io::Write;

    let mut line = format!(
        "mixer returns arrival diag: {name}, offset {} us",
        offset.as_micros()
    );
    for mixer in TIMED_MIXERS {
        let mut query = gst::query::Latency::new();
        let answer = pipeline
            .by_name(mixer)
            .filter(|element| element.query(&mut query))
            .map(|_| query.result());
        line += &format!("; {mixer} latency (live, min, max) {answer:?}");
    }
    for (label, arrived) in arrivals {
        let Ok(arrived) = arrived.lock().map(|arrived| *arrived) else {
            continue;
        };
        let oldest = arrived
            .oldest_ms
            .map_or_else(|| "unknown".to_string(), |ms| format!("{ms:.1} ms"));
        line += &format!(
            "; {label}: {} buffers of up to {:.1} ms, {} GAP, oldest on arrival {oldest}",
            arrived.buffers, arrived.longest_ms, arrived.gaps
        );
    }
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// The writes whose `volume` is recorded buffer by buffer (#2086).
const RAMP_WATCHED: [&str; 2] = ["ch3_to_main", "ch3_fader"];

/// Start a fresh flow, make `writes` on it and return, for each write, the
/// largest second difference in each of `OUTPUTS`. Each write must change the
/// level in Main, and in return 1 too if `in_return`.
fn steps_of_writes(writes: &[(&str, PV)], in_return: bool, offset: Duration) -> Vec<[f32; 2]> {
    let mut flow = returns_flow();
    for (index, (amplitude, frequency)) in STEP_TONES.iter().enumerate() {
        let id = format!("tone{}", index + 1);
        let tone = flow
            .elements
            .iter_mut()
            .find(|e| e.id == id)
            .expect("a tone");
        tone.properties
            .insert("volume".to_string(), PV::Float(*amplitude));
        tone.properties
            .insert("freq".to_string(), PV::Float(*frequency));
    }
    flow.blocks[0]
        .properties
        .insert("group1_fader".to_string(), PV::Float(1.0));
    flow.elements.push(elem(
        "main",
        "appsink",
        vec![("sync", PV::Bool(false)), ("async", PV::Bool(false))],
    ));
    link(&mut flow, "mix:main_out", "main:sink");
    // The group 1 bus, recorded for the diagnostic only (#2015). The queue keeps
    // the recording off the group's thread.
    flow.elements.push(elem("group_queue", "queue", vec![]));
    flow.elements.push(elem(
        "group",
        "appsink",
        vec![("sync", PV::Bool(false)), ("async", PV::Bool(false))],
    ));
    link(&mut flow, "mix:group_out_1", "group_queue:sink");
    link(&mut flow, "group_queue:src", "group:sink");

    let main_loop = gst::glib::MainLoop::new(None, false);
    let thread = {
        let ml = main_loop.clone();
        std::thread::spawn(move || ml.run())
    };
    let manager = common::manager::build_with(
        &flow,
        EventBroadcaster::with_capacity(4096),
        std::env::temp_dir(),
    )
    .expect("build the flow with returns");
    let mut started = Started {
        manager,
        main_loop,
        thread: Some(thread),
    };
    let pipeline = started.manager.pipeline().clone();
    let recordings = [record(&pipeline, "main"), record(&pipeline, "ret1")];
    let group = record(&pipeline, "group");
    let group_volume = pipeline
        .by_name("mix:group0_volume")
        .expect("the group 1 volume");
    let arrivals = arrivals(&pipeline);
    // What the written `volume` does around the writes #2086 failed on.
    let ramps: Vec<_> = writes
        .iter()
        .map(|(name, _)| {
            RAMP_WATCHED.contains(name).then(|| {
                let element_id = format!("mix:{}", mixer_property(name).mapping.element_id);
                let volume = pipeline
                    .by_name(&element_id)
                    .unwrap_or_else(|| panic!("no element {element_id}"));
                audio_mixer_ramp_diag::watch(&volume)
            })
        })
        .collect();
    let runtime = tokio::runtime::Handle::current();
    let started = run_bounded(move |progress| {
        let _runtime = runtime.enter();
        progress.at("start the flow");
        started.manager.start().expect("start the flow");
        started
    });

    std::thread::sleep(Duration::from_secs(1) + offset);
    writes
        .iter()
        .zip(&ramps)
        .map(|((name, value), ramp)| {
            for recording in recordings.iter().chain([&group]) {
                let (samples, gaps, times) = &mut *recording.lock().unwrap();
                samples.clear();
                gaps.clear();
                times.clear();
            }
            for (_, arrived) in &arrivals {
                *arrived.lock().unwrap() = Arrived::default();
            }
            std::thread::sleep(Duration::from_millis(300));
            let written = [&recordings[0], &group].map(|r| r.lock().unwrap().0.len());
            let position = group_volume.query_position::<gst::ClockTime>();
            let before_write = ramp.as_ref().map(|ramp| ramp.read());
            write_property(&started.manager, name, value.clone());
            let after_write = ramp.as_ref().map(|ramp| ramp.read());
            std::thread::sleep(Duration::from_millis(500));
            let recorded = recordings
                .each_ref()
                .map(|recording| recording.lock().unwrap().clone());
            let group = group.lock().unwrap().clone();
            // Before the assertions, so that a failing run shows the line.
            report_write(name, value, offset, &recorded, &group, written, position);
            report_arrivals(name, offset, &pipeline, &arrivals);
            if let (Some(ramp), Some(before), Some(after)) = (ramp, before_write, after_write) {
                let what = format!("{name}, offset {} us", offset.as_micros());
                ramp.report(&what, before, after);
            }
            let mut largest = [0.0_f32; 2];
            for (index, (samples, _, _)) in recorded.into_iter().enumerate() {
                let output = OUTPUTS[index];
                assert!(samples.len() > 24_000, "{name}, {output}: too short");
                // A write that did nothing would show no step either. A group
                // control does not reach a return, so only Main changes then.
                if index == 0 || in_return {
                    let before = rms_db(&samples[..9600]);
                    let after = rms_db(&samples[samples.len() - 9600..]);
                    assert!(
                        (before - after).abs() > 0.5,
                        "{name}, {output}: level did not change, {before:.2} to {after:.2} dB"
                    );
                }
                largest[index] = largest_second_difference(&samples);
            }
            largest
        })
        .collect()
}

/// The first live change of a gate or fader after a start makes no step in
/// Main or in a return (#1993), and neither does any mute or unmute of a group
/// (#2015). A step's size depends on the phase of the tone when it lands, and
/// on how far behind the mixer is then, so each change is made on several fresh
/// flows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_change_after_a_start_makes_no_step() {
    use std::io::Write;

    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    let mute = |on| ("group1_mute", PV::Bool(on));
    // Each case: the writes, whether they reach return 1, and on how many
    // flows they are made.
    let cases = [
        (vec![("ch3_to_main", PV::Bool(false))], true, 4_u32),
        (vec![("ch3_fader", PV::Float(0.25))], true, 4),
        (
            [true, false, true, false, true, false].map(mute).to_vec(),
            false,
            8,
        ),
    ];
    let mut failures = Vec::new();
    for (writes, in_return, runs) in cases {
        for run in 0..runs {
            let offset = Duration::from_micros(2700) * run;
            let steps = steps_of_writes(&writes, in_return, offset);
            for (index, ((name, _), [main, ret])) in writes.iter().zip(steps).enumerate() {
                let line = format!(
                    "first ramp: run {run}, write {index} {name}: \
                     second difference Main {main:.4}, return 1 {ret:.4}"
                );
                let _ = writeln!(std::io::stderr(), "{line}");
                if main.max(ret) > MAX_SECOND_DIFFERENCE {
                    failures.push(line);
                }
            }
        }
    }
    assert!(failures.is_empty(), "steps: {failures:#?}");
}

/// `describe_recording` on a tone with 10 ms of zeros, one mixer buffer, at a
/// known place. The hole starts on a peak of the tone and ends on a zero
/// crossing, so the largest second difference is at the last sample before it.
/// That sample is in the second buffer, so its stream time is counted from that
/// buffer's, less the delay.
#[test]
fn a_step_diagnostic_places_a_hole_in_a_tone() {
    gst::init().unwrap();
    // 125 Hz at 48 kHz: 384 samples a period, so sample 4704 is a peak.
    let mut samples: Vec<f32> = (0..9600_u32)
        .map(|index| {
            let phase = std::f64::consts::TAU * f64::from(index) / 384.0;
            (0.5 * phase.sin()) as f32
        })
        .collect();
    samples[4704..5184].fill(0.0);
    // A shorter run, later, which is not the one to report.
    samples[6000..6100].fill(0.0);

    // Buffers from samples 0 and 4320, with a jump in time between them.
    let times = vec![
        (0, gst::ClockTime::from_mseconds(1000)),
        (4320, gst::ClockTime::from_mseconds(2000)),
    ];
    let recorded = (samples, vec![4704..4944, 4944..5184], times);
    assert_eq!(
        describe_recording(&recorded, 2400, gst::ClockTime::from_mseconds(5)),
        "9600 samples, written at sample 2400, \
         largest second difference 0.5001 at sample 4703 \
         (48.0 ms from the write, stream time 2002.98 ms), \
         longest zero run 480 samples from sample 4704 (48.0 ms from the write), \
         2 GAP buffers"
    );
}

/// A mixer with no return configured has the elements it had before returns
/// existed. The last assertions, that a configured return adds its own mixer
/// only, fail without the return code.
#[test]
fn a_mixer_without_returns_has_no_extra_elements() {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    let builder = strom::blocks::builtin::mixer::MixerBuilder;
    let ids = |pairs: &[(&str, PV)]| -> BTreeSet<String> {
        builder
            .build("mix", &properties(pairs), &common::block::context())
            .expect("mixer builds")
            .elements
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    };
    let plain = ids(&[("num_channels", PV::UInt(3))]);
    let off = ids(&[
        ("num_channels", PV::UInt(3)),
        ("ch1_return", PV::Bool(false)),
        ("ch1_return_include_own", PV::Bool(true)),
    ]);
    assert_eq!(plain, off);
    assert!(!off.iter().any(|id| id.starts_with("mix:return_")));

    let on = ids(&[
        ("num_channels", PV::UInt(3)),
        ("ch1_return", PV::Bool(true)),
    ]);
    assert!(on.contains("mix:return_mixer_0"));
    assert!(!on.contains("mix:return_mixer_1"));
}

/// CPU time of the streaming threads of a mixer with eight live tones, in
/// clock ticks over `MEASURE`. Only this pipeline's threads are counted, as
/// other tests run beside this one.
#[cfg(target_os = "linux")]
fn streaming_thread_ticks(returns: usize) -> (u64, usize) {
    const MEASURE: Duration = Duration::from_secs(5);
    const CHANNELS: usize = 8;

    let mut pairs = vec![("num_channels".to_string(), PV::UInt(CHANNELS as u64))];
    pairs.extend((1..=returns).map(|ch| (format!("ch{ch}_return"), PV::Bool(true))));
    let properties: HashMap<String, PV> = pairs.into_iter().collect();
    let built = strom::blocks::builtin::mixer::MixerBuilder
        .build("mix", &properties, &common::block::context())
        .expect("mixer builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);
    for channel in 0..CHANNELS {
        let source = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .property("volume", 0.05_f64)
            .build()
            .expect("audiotestsrc");
        pipeline.add(&source).expect("add the source");
        source
            .link(&by_id[&format!("mix:convert_{channel}")])
            .expect("link the source");
    }

    // A streaming thread posts Enter itself, so `thread-self` is that thread.
    let threads = Arc::new(Mutex::new(BTreeSet::new()));
    let entered = Arc::clone(&threads);
    pipeline
        .bus()
        .expect("a pipeline has a bus")
        .set_sync_handler(move |_, message| {
            if let gst::MessageView::StreamStatus(status) = message.view() {
                if status.get().0 == gst::StreamStatusType::Enter {
                    if let Ok(path) = std::fs::read_link("/proc/thread-self") {
                        entered.lock().unwrap().insert(path);
                    }
                }
            }
            gst::BusSyncReply::Drop
        });
    let ticks = || -> u64 {
        threads
            .lock()
            .unwrap()
            .iter()
            .filter_map(|path| {
                let stat = std::path::Path::new("/proc").join(path).join("stat");
                let stat = std::fs::read_to_string(stat).ok()?;
                // utime and stime are the 14th and 15th fields; the 2nd, the
                // thread name, may hold spaces.
                let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
                let user: u64 = fields.next()?.parse().ok()?;
                let system: u64 = fields.next()?.parse().ok()?;
                Some(user + system)
            })
            .sum()
    };

    pipeline
        .set_state(gst::State::Playing)
        .expect("start the mixer");
    std::thread::sleep(Duration::from_secs(1));
    let before = ticks();
    std::thread::sleep(MEASURE);
    let used = ticks().saturating_sub(before);
    let count = threads.lock().unwrap().len();
    pipeline
        .set_state(gst::State::Null)
        .expect("stop the mixer");
    (used, count)
}

/// A measurement, not a guard: it prints the CPU time with returns off and on.
#[cfg(target_os = "linux")]
#[test]
fn cpu_time_of_returns_is_reported() {
    use std::io::Write;

    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    let (off, off_threads) = streaming_thread_ticks(0);
    let (on, on_threads) = streaming_thread_ticks(8);
    let _ = writeln!(
        std::io::stderr(),
        "mixer returns CPU, 8 channels, 5 s: off {off} ticks on {off_threads} threads, \
         8 returns {on} ticks on {on_threads} threads (1 tick = 10 ms)"
    );
    assert!(on_threads > off_threads, "the returns added no thread");
    assert!(off > 0, "no CPU time was read from the streaming threads");
}
