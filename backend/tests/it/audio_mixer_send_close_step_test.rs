//! A diagnostic for #2023 (#2084): closes a gated group send and a gated aux
//! send of the audio mixer many times, and reports every step larger than
//! `MAX_STEP` with where it shows: at the send's `volume`, at the send's gate,
//! or only at the bus.
//!
//! A step is reported, not asserted. The test fails only when its setup does:
//! the flow does not start, a probe sees no buffer, or a send is never heard.
//!
//! The mixer is built by the real `MixerBuilder` in a flow run by a real
//! `PipelineManager`, so the writes take the volume ramp and drive the gates.

use crate::common;
use crate::vision_mixer_input_format::{elem, link};

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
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
    "fakesink",
];

/// How long the test waits for something that must happen.
const DEADLINE: Duration = Duration::from_secs(30);

/// The bound of the whole test, for a call that never returns. The cycles
/// stop at their own budgets well before it.
const TEST_TIMEOUT: Duration = Duration::from_secs(280);

/// Largest step between two samples that is not reported, as in the click test
/// of `audio_mixer_idle_send_test`.
const MAX_STEP: f32 = 0.03;

/// -40 dBFS.
const AUDIBLE: f32 = 0.01;

/// The window of one closing around its write, in ns. It ends early where the
/// next closing's window starts, so that a step is counted once.
const BEFORE_WRITE: u64 = 100_000_000;
const AFTER_WRITE: u64 = 600_000_000;

/// How long a send stays closed before the next opening.
const CLOSED_FOR: Duration = Duration::from_millis(150);

/// Buffers a probe has room for, about three times what the longest case sends
/// in the bus's 10 ms buffers.
const CAPACITY: usize = 32_768;

/// No stream time.
const NONE: u64 = u64::MAX;

struct Case {
    name: &'static str,
    cycles: u64,
    /// The case stops here with fewer cycles on a slow runner.
    budget: Duration,
    open_for: fn(u64) -> Duration,
}

/// Open, wait, close, wait.
const STEADY: Case = Case {
    name: "steady",
    cycles: 300,
    budget: Duration::from_secs(96),
    open_for: |_| Duration::from_millis(150),
};

/// Closed 10 to 40 ms after it was opened, inside the ramp's `GATE_LEAD`.
const QUICK: Case = Case {
    name: "quick",
    cycles: 100,
    budget: Duration::from_secs(19),
    open_for: |cycle| Duration::from_millis(10 + (cycle * 7) % 31),
};

struct SendUnderTest {
    name: &'static str,
    /// The send's `volume` element.
    volume: &'static str,
    /// The element whose sink pad is the bus input.
    bus: &'static str,
}

const SENDS: [SendUnderTest; 2] = [
    SendUnderTest {
        name: "group",
        volume: "mix:to_grp0_vol_0",
        bus: "mix:group0_volume",
    },
    SendUnderTest {
        name: "aux",
        volume: "mix:aux_send_0_0",
        bus: "mix:aux0_volume",
    },
];

fn properties(pairs: &[(&str, PV)]) -> HashMap<String, PV> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

/// The click test's flow: one 200 Hz tone into a mixer with one muted group and
/// one aux bus, and Main into a `fakesink`.
fn mixer_flow() -> Flow {
    let mixer = properties(&[
        ("num_channels", PV::UInt(1)),
        ("num_groups", PV::UInt(1)),
        ("num_aux_buses", PV::UInt(1)),
        ("group1_mute", PV::Bool(true)),
        ("dsp_backend", PV::String("stromdsp".to_string())),
    ]);
    let computed_external_pads =
        strom::blocks::builtin::mixer::MixerBuilder.get_external_pads(&mixer);
    let mut flow = Flow::new("audio_mixer_send_close_step");
    flow.blocks.push(BlockInstance {
        id: "mix".to_string(),
        block_definition_id: "builtin.mixer".to_string(),
        name: None,
        properties: mixer,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    });
    flow.elements.push(elem(
        "tone1",
        "audiotestsrc",
        vec![
            ("is-live", PV::Bool(true)),
            ("volume", PV::Float(0.5)),
            ("freq", PV::Float(200.0)),
        ],
    ));
    flow.elements.push(elem(
        "caps1",
        "capsfilter",
        vec![(
            "caps",
            PV::String("audio/x-raw,rate=48000,channels=2".to_string()),
        )],
    ));
    link(&mut flow, "tone1:src", "caps1:sink");
    link(&mut flow, "caps1:src", "mix:input_1");
    flow.elements
        .push(elem("main", "fakesink", vec![("sync", PV::Bool(false))]));
    link(&mut flow, "mix:main_out", "main:sink");
    flow
}

/// A started flow. Stops it and the main loop when the test ends, also on a
/// failed assertion.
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
    fn build(flow: &Flow, events: EventBroadcaster) -> Self {
        // The meter handler is a glib signal watch: it only dispatches while a
        // main loop runs.
        let main_loop = gst::glib::MainLoop::new(None, false);
        let thread = {
            let main_loop = main_loop.clone();
            std::thread::spawn(move || main_loop.run())
        };
        let manager = common::manager::build_with(flow, events, std::env::temp_dir())
            .expect("build the flow with the audio mixer");
        Started {
            manager,
            main_loop,
            thread: Some(thread),
        }
    }

    fn element(&self, element: &str) -> gst::Element {
        self.manager
            .pipeline()
            .by_name(element)
            .unwrap_or_else(|| panic!("no element {element}"))
    }

    fn pad(&self, element: &str, pad: &str) -> gst::Pad {
        self.element(element)
            .static_pad(pad)
            .unwrap_or_else(|| panic!("no pad {element}.{pad}"))
    }

    fn set_volume(&self, element: &str, volume: f64) {
        self.manager
            .update_element_property(element, "volume", &PV::Float(volume), None)
            .unwrap_or_else(|e| panic!("write {element}.volume: {e}"));
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "waited {DEADLINE:?} for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The largest step of one buffer, or the step into or out of a hole.
#[derive(Default)]
struct Entry {
    at: AtomicU64,
    step: AtomicU32,
    peak: AtomicU32,
}

/// What a buffer probe records. Everything is allocated before the probe is
/// added, and only the pad's streaming thread writes.
struct Record {
    entries: Box<[Entry]>,
    used: AtomicUsize,
    lost: AtomicU64,
    buffers: AtomicU64,
    /// The last sample seen, and the stream time where its buffer ended.
    last: AtomicU32,
    end: AtomicU64,
}

impl Record {
    fn new() -> Self {
        Record {
            entries: (0..CAPACITY).map(|_| Entry::default()).collect(),
            used: AtomicUsize::new(0),
            lost: AtomicU64::new(0),
            buffers: AtomicU64::new(0),
            last: AtomicU32::new(0.0_f32.to_bits()),
            end: AtomicU64::new(NONE),
        }
    }

    fn push(&self, at: u64, step: f32, peak: f32) {
        let used = self.used.load(Ordering::Relaxed);
        let Some(entry) = self.entries.get(used) else {
            self.lost.fetch_add(1, Ordering::Relaxed);
            return;
        };
        entry.at.store(at, Ordering::Relaxed);
        entry.step.store(step.to_bits(), Ordering::Relaxed);
        entry.peak.store(peak.to_bits(), Ordering::Relaxed);
        self.used.store(used + 1, Ordering::Release);
    }

    /// `(stream time, step, peak)` of everything recorded.
    fn read(&self) -> Vec<(u64, f32, f32)> {
        self.entries[..self.used.load(Ordering::Acquire)]
            .iter()
            .map(|entry| {
                (
                    entry.at.load(Ordering::Relaxed),
                    f32::from_bits(entry.step.load(Ordering::Relaxed)),
                    f32::from_bits(entry.peak.load(Ordering::Relaxed)),
                )
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
enum Format {
    S16,
    S32,
    F32,
    F64,
}

impl Format {
    fn width(self) -> usize {
        match self {
            Format::S16 => 2,
            Format::S32 | Format::F32 => 4,
            Format::F64 => 8,
        }
    }

    /// The little endian sample at the start of `b`, at least `width` long.
    fn sample(self, b: &[u8]) -> f32 {
        match self {
            Format::S16 => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0,
            Format::S32 => {
                (f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) / 2_147_483_648.0) as f32
            }
            Format::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            Format::F64 => {
                f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32
            }
        }
    }
}

/// The sample format and channel count negotiated on `pad`.
fn layout(pad: &gst::Pad) -> (Format, usize) {
    let caps = pad.current_caps().expect("the pad has caps");
    let s = caps.structure(0).expect("caps have a structure");
    assert_eq!(s.get::<i32>("rate").expect("a rate"), 48_000, "{caps:?}");
    let format = match s.get::<&str>("format").expect("a format") {
        "S16LE" => Format::S16,
        "S32LE" => Format::S32,
        "F32LE" => Format::F32,
        "F64LE" => Format::F64,
        other => panic!("a format the test does not read: {other}"),
    };
    let channels = s.get::<i32>("channels").expect("channels");
    (format, usize::try_from(channels).expect("channels").max(1))
}

/// Record the first channel of every buffer through `pad`. A hole in the
/// stream times counts as silence.
fn tap(pad: &gst::Pad) -> (gst::PadProbeId, Arc<Record>) {
    let (format, channels) = layout(pad);
    let record = Arc::new(Record::new());
    let seen = Arc::clone(&record);
    let probe = pad
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data else {
                return gst::PadProbeReturn::Ok;
            };
            let (Ok(map), Some(pts)) = (buffer.map_readable(), buffer.pts()) else {
                return gst::PadProbeReturn::Ok;
            };
            let pts = pts.nseconds();
            let end = seen.end.load(Ordering::Relaxed);
            let mut last = None;
            if end != NONE {
                last = Some(f32::from_bits(seen.last.load(Ordering::Relaxed)));
                if pts > end + 1_000_000 {
                    // Into the hole here, and out of it below.
                    let into = last.replace(0.0).unwrap_or(0.0).abs();
                    seen.push(end, into, into);
                }
            }
            let (mut step, mut at, mut peak) = (0.0_f32, pts, 0.0_f32);
            let frame_size = format.width() * channels;
            let frames = (map.len() / frame_size) as u64;
            for (i, frame) in (0u64..).zip(map.as_slice().chunks_exact(frame_size)) {
                let sample = format.sample(frame);
                if let Some(last) = last.replace(sample) {
                    if (sample - last).abs() > step {
                        step = (sample - last).abs();
                        at = pts + i * 1_000_000_000 / 48_000;
                    }
                }
                peak = peak.max(sample.abs());
            }
            seen.push(at, step, peak);
            if let Some(last) = last {
                seen.last.store(last.to_bits(), Ordering::Relaxed);
            }
            seen.end
                .store(pts + frames * 1_000_000_000 / 48_000, Ordering::Relaxed);
            seen.buffers.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        })
        .expect("add the probe");
    (probe, record)
}

/// The stream time of the first buffer a gate dropped, each time it stopped
/// passing buffers on: a buffer that reached its sink pad and not its src pad.
struct Drops {
    /// The buffer inside the gate, `NONE` once it has come out.
    inside: AtomicU64,
    passed: AtomicBool,
    times: Box<[AtomicU64]>,
    used: AtomicUsize,
    buffers: AtomicU64,
}

fn watch_gate(sink: &gst::Pad, src: &gst::Pad) -> ([gst::PadProbeId; 2], Arc<Drops>) {
    let drops = Arc::new(Drops {
        inside: AtomicU64::new(NONE),
        passed: AtomicBool::new(false),
        times: (0..CAPACITY).map(|_| AtomicU64::new(NONE)).collect(),
        used: AtomicUsize::new(0),
        buffers: AtomicU64::new(0),
    });
    let seen = Arc::clone(&drops);
    let out = src
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            seen.inside.store(NONE, Ordering::Relaxed);
            seen.passed.store(true, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        })
        .expect("add the probe");
    let seen = Arc::clone(&drops);
    let into = sink
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data else {
                return gst::PadProbeReturn::Ok;
            };
            let pts = buffer.pts().map_or(NONE, gst::ClockTime::nseconds);
            let before = seen.inside.swap(pts, Ordering::Relaxed);
            if before != NONE && seen.passed.swap(false, Ordering::Relaxed) {
                let used = seen.used.load(Ordering::Relaxed);
                if let Some(time) = seen.times.get(used) {
                    time.store(before, Ordering::Relaxed);
                    seen.used.store(used + 1, Ordering::Release);
                }
            }
            seen.buffers.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        })
        .expect("add the probe");
    ([into, out], drops)
}

/// The send's `volume` position just before each of the two writes.
struct Cycle {
    opened: u64,
    closed: u64,
}

const POINTS: [&str; 3] = ["volume src", "valve src", "bus"];

fn log(line: String) {
    let _ = writeln!(std::io::stderr(), "CLOSE-STEP #2023 {line}");
}

/// Open and close `send` as `case` says, and report what was heard.
fn run_case(started: &Started, case: &Case, send: &SendUnderTest) {
    let what = format!("{} {}", case.name, send.name);
    let volume = started.element(send.volume);
    let gate = format!("{}_sendgate", send.volume);
    let pads = [
        started.pad(send.volume, "src"),
        started.pad(&gate, "src"),
        started.pad(send.bus, "sink"),
    ];
    let taps = pads.each_ref().map(tap);
    let gate_sink = started.pad(&gate, "sink");
    let (gate_probes, drops) = watch_gate(&gate_sink, &pads[1]);
    let position = || {
        volume
            .query_position::<gst::ClockTime>()
            .expect("the send's volume has a position")
            .nseconds()
    };

    let until = Instant::now() + case.budget;
    let mut cycles = Vec::new();
    for cycle in 0..case.cycles {
        if Instant::now() >= until {
            break;
        }
        let opened = position();
        started.set_volume(send.volume, 1.0);
        std::thread::sleep((case.open_for)(cycle));
        let closed = position();
        started.set_volume(send.volume, 0.0);
        std::thread::sleep(CLOSED_FOR);
        cycles.push(Cycle { opened, closed });
    }
    let last = cycles.last().expect("at least one cycle").closed;
    // The volume and the bus send buffers also while the send is closed.
    for (_, record) in [&taps[0], &taps[2]] {
        wait_until("the last closing's window to pass", || {
            let end = record.end.load(Ordering::Relaxed);
            end != NONE && end > last + AFTER_WRITE
        });
    }

    let [into, out] = gate_probes;
    gate_sink.remove_probe(into);
    pads[1].remove_probe(out);
    let mut records = Vec::new();
    for ((probe, record), (pad, point)) in taps.into_iter().zip(pads.iter().zip(POINTS)) {
        pad.remove_probe(probe);
        assert!(
            record.buffers.load(Ordering::Relaxed) > 0,
            "{what}: the probe at {point} saw no buffer"
        );
        assert_eq!(
            record.lost.load(Ordering::Relaxed),
            0,
            "{what}: the probe at {point} ran out of room"
        );
        let mut entries = record.read();
        // A gate that closed on a sounding sample and has passed nothing since.
        let left = f32::from_bits(record.last.load(Ordering::Relaxed)).abs();
        if point == "valve src" && left > MAX_STEP {
            entries.push((record.end.load(Ordering::Relaxed), left, left));
        }
        // The quick case may close every send before its ramp starts.
        if case.name == STEADY.name {
            assert!(
                entries.iter().any(|(_, _, peak)| *peak > AUDIBLE),
                "{what}: the send was never heard at {point}"
            );
        }
        records.push(entries);
    }
    assert!(
        drops.buffers.load(Ordering::Relaxed) > 0,
        "{what}: the probe at the gate's sink saw no buffer"
    );
    let dropped: Vec<u64> = drops.times[..drops.used.load(Ordering::Acquire)]
        .iter()
        .map(|time| time.load(Ordering::Relaxed))
        .collect();

    let mut steps = [0u32; 3];
    let (mut heard, mut gated) = (0u32, 0u32);
    for (i, cycle) in cycles.iter().enumerate() {
        let next = cycles.get(i + 1);
        let next_open = next.map_or(NONE, |c| c.opened);
        let from = cycle.closed.saturating_sub(BEFORE_WRITE);
        let to = next.map_or(NONE, |c| c.closed.saturating_sub(BEFORE_WRITE));
        let to = to.min(cycle.closed + AFTER_WRITE);
        heard += u32::from(
            records[0]
                .iter()
                .any(|(at, _, peak)| (cycle.opened..next_open).contains(at) && *peak > AUDIBLE),
        );
        let dropped_at = dropped
            .iter()
            .copied()
            .find(|time| (cycle.opened..next_open).contains(time));
        gated += u32::from(dropped_at.is_some());

        let largest = [0, 1, 2].map(|point| {
            records[point]
                .iter()
                .filter(|(at, _, _)| (from..to).contains(at))
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(at, step, _)| (*at, *step))
        });
        let mut found = false;
        for (count, largest) in steps.iter_mut().zip(largest) {
            if largest.is_some_and(|(_, step)| step > MAX_STEP) {
                *count += 1;
                found = true;
            }
        }
        if !found {
            continue;
        }
        let points: Vec<String> = POINTS
            .iter()
            .zip(largest)
            .map(|(point, largest)| {
                let Some((at, step)) = largest else {
                    return format!("{point}: no buffer in the window");
                };
                let side = match dropped_at {
                    Some(time) if at < time => "before the drop",
                    Some(_) => "at or after the drop",
                    None => "no drop",
                };
                format!(
                    "{point}: {step} at {at} ns ({} us from the write, {side})",
                    (at as i64 - cycle.closed as i64) / 1000
                )
            })
            .collect();
        let dropped_at = dropped_at.map_or("none".to_string(), |time| format!("{time} ns"));
        log(format!(
            "step {what} closing {i}: opened at {} ns, write at {} ns, first dropped {dropped_at}; {}",
            cycle.opened,
            cycle.closed,
            points.join("; ")
        ));
    }
    log(format!(
        "{what}: {} closings; steps > {MAX_STEP} at volume src {}, at valve src {}, at bus {}",
        cycles.len(),
        steps[0],
        steps[1],
        steps[2]
    ));
    log(format!(
        "note {what}: heard at volume src after {heard} of {} openings, gate dropped after {gated}",
        cycles.len()
    ));
}

fn close_the_gated_sends() {
    let mut started = Started::build(&mixer_flow(), EventBroadcaster::with_capacity(16));
    started.manager.start().expect("start the flow");
    let pads: Vec<gst::Pad> = SENDS
        .iter()
        .flat_map(|send| {
            let gate = format!("{}_sendgate", send.volume);
            [
                started.pad(send.volume, "src"),
                started.pad(&gate, "src"),
                started.pad(send.bus, "sink"),
            ]
        })
        .collect();
    wait_until("the flow to run for 1.5 s with caps on every pad", || {
        pads.iter().all(|pad| pad.current_caps().is_some())
            && started
                .manager
                .pipeline()
                .current_running_time()
                .is_some_and(|time| time.nseconds() > 1_500_000_000)
    });
    for case in [&STEADY, &QUICK] {
        for send in &SENDS {
            run_case(&started, case, send);
        }
    }
}

/// A diagnostic, not a guard: see the top of the file.
#[test]
fn steps_when_a_gated_send_closes_are_reported() {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    // The gate's delayed close needs a tokio runtime around the writes.
    common::bounded::run_async_within(TEST_TIMEOUT, || async { close_the_gated_sends() });
}
