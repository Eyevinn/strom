//! The audio mixer passes no buffers into a group or aux send that is closed,
//! and a send opened or closed on a running flow does so without a click
//! (#1977).
//!
//! The mixer is built by the real `MixerBuilder` in a flow run by a real
//! `PipelineManager`, so live writes take the volume ramp. The send queues and
//! the buses are watched by their element ids.

use crate::common;
use crate::vision_mixer_input_format::{elem, link};

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::blocks::BlockBuilder;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::block::{BlockInstance, Position};
use strom_types::{Flow, PropertyValue as PV, StromEvent};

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

/// How long a test waits for something that must happen.
const DEADLINE: Duration = Duration::from_secs(30);

/// A send must be heard this soon after it is opened, in stream time.
const HEARD_WITHIN: u64 = 100_000_000;

/// How often the group and the aux send are opened again.
const REOPENS: usize = 8;

/// -40 dBFS.
const AUDIBLE: f32 = 0.01;

/// Largest step between two samples of a bus. The 200 Hz tone at 0.5 moves at
/// most 0.013 per sample and a 20 ms ramp adds 0.0006; a send cut open or
/// closed mid-wave steps by up to 0.5.
const MAX_STEP: f32 = 0.03;

fn properties(pairs: &[(&str, PV)]) -> HashMap<String, PV> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.clone()))
        .collect()
}

/// `tones` 200 Hz tones into the first channels of a mixer, and Main into a
/// `fakesink`.
fn mixer_flow(mixer: HashMap<String, PV>, tones: usize) -> Flow {
    let computed_external_pads =
        strom::blocks::builtin::mixer::MixerBuilder.get_external_pads(&mixer);
    let mut flow = Flow::new("audio_mixer_idle_send");
    flow.blocks.push(BlockInstance {
        id: "mix".to_string(),
        block_definition_id: "builtin.mixer".to_string(),
        name: None,
        properties: mixer,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    });
    for channel in 1..=tones {
        flow.elements.push(elem(
            &format!("tone{channel}"),
            "audiotestsrc",
            vec![
                ("is-live", PV::Bool(true)),
                ("volume", PV::Float(0.5)),
                ("freq", PV::Float(200.0)),
            ],
        ));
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
            &format!("mix:input_{channel}"),
        );
    }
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

    fn pad(&self, element: &str, pad: &str) -> gst::Pad {
        self.manager
            .pipeline()
            .by_name(element)
            .and_then(|element| element.static_pad(pad))
            .unwrap_or_else(|| panic!("no pad {element}.{pad}"))
    }

    fn set_volume(&self, element: &str, volume: f64) {
        self.manager
            .update_element_property(element, "volume", &PV::Float(volume), None)
            .unwrap_or_else(|e| panic!("write {element}.volume: {e}"));
    }

    fn running_time(&self) -> u64 {
        self.manager
            .pipeline()
            .current_running_time()
            .expect("the pipeline has a running time")
            .nseconds()
    }

    fn min_latency(&self, element: &str) -> u64 {
        let mut query = gst::query::Latency::new();
        assert!(
            self.pad(element, "sink").peer_query(&mut query),
            "latency query upstream of {element}"
        );
        query.result().1.nseconds()
    }
}

fn count(pad: &gst::Pad) -> Arc<AtomicU64> {
    let buffers = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&buffers);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        seen.fetch_add(1, Ordering::Relaxed);
        gst::PadProbeReturn::Ok
    });
    buffers
}

/// Counts the RECONFIGURE events that go upstream through `pad`.
fn count_reconfigures(pad: &gst::Pad) -> Arc<AtomicU64> {
    let events = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&events);
    pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(ref event)) = info.data {
            if event.type_() == gst::EventType::Reconfigure {
                seen.fetch_add(1, Ordering::Relaxed);
            }
        }
        gst::PadProbeReturn::Ok
    });
    events
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "waited {DEADLINE:?} for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The queue of every send of a 12 channel, 2 group, 2 aux mixer to a group
/// or an aux bus. The solo sends are not gated.
fn send_queues() -> Vec<String> {
    let mut ids = Vec::new();
    for ch in 0..12 {
        for bus in 0..2 {
            ids.push(format!("mix:to_grp{bus}_queue_{ch}"));
            ids.push(format!("mix:aux_queue_{ch}_{bus}"));
        }
    }
    ids
}

/// The ids of the send queues that got a buffer during `window`.
fn busy(queues: &[(String, Arc<AtomicU64>)], window: Duration) -> Vec<String> {
    for (_, buffers) in queues {
        buffers.store(0, Ordering::Relaxed);
    }
    std::thread::sleep(window);
    queues
        .iter()
        .filter(|(_, buffers)| buffers.load(Ordering::Relaxed) > 0)
        .map(|(id, _)| id.clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_sends_pass_no_buffers_and_unused_buses_meter_silence() {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    let flow = mixer_flow(
        properties(&[
            ("num_channels", PV::UInt(12)),
            ("num_groups", PV::UInt(2)),
            ("num_aux_buses", PV::UInt(2)),
            ("dsp_backend", PV::String("stromdsp".to_string())),
        ]),
        12,
    );
    let events = EventBroadcaster::with_capacity(8192);
    let mut rx = events.subscribe();
    let mut started = Started::build(&flow, events);
    let queues: Vec<_> = send_queues()
        .into_iter()
        .map(|id| {
            let buffers = count(&started.pad(&id, "sink"));
            (id, buffers)
        })
        .collect();
    let main = count(&started.pad("main", "sink"));
    started.manager.start().expect("start the flow");
    wait_until("Main to run", || main.load(Ordering::Relaxed) > 50);

    // Meters of the unused buses: one message per 100 ms, silent. A bus that
    // ran ahead of the clock would post far more.
    while rx.try_recv().is_ok() {}
    let mut meters: HashMap<String, u32> = HashMap::new();
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        match rx.try_recv() {
            Ok(StromEvent::MeterData {
                element_id, peak, ..
            }) => {
                let bus = element_id.trim_start_matches("mix:meter:");
                if bus.starts_with("group") || bus.starts_with("aux") {
                    assert!(
                        peak.iter().all(|db| *db < -90.0),
                        "{element_id} is not silent: {peak:?}"
                    );
                    *meters.entry(element_id).or_default() += 1;
                }
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    for bus in ["group1", "group2", "aux1", "aux2"] {
        let seen = meters
            .get(&format!("mix:meter:{bus}"))
            .copied()
            .unwrap_or(0);
        assert!(
            (10..=30).contains(&seen),
            "{bus}: {seen} meter messages in 2 s: {meters:?}"
        );
    }

    let window = Duration::from_secs(2);
    assert_eq!(busy(&queues, window), Vec::<String>::new());

    // Channel 1 to group 1: that send only.
    started.set_volume("mix:to_grp0_vol_0", 1.0);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(busy(&queues, window), ["mix:to_grp0_queue_0"]);

    started.set_volume("mix:to_grp0_vol_0", 0.0);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(busy(&queues, window), Vec::<String>::new());
}

/// What has passed a pad: the stream time, the first channel and the GAP flag
/// of each buffer.
#[derive(Default)]
struct Heard {
    buffers: Vec<(u64, Vec<f32>, bool)>,
    unread: Option<String>,
}

type Tap = Arc<Mutex<Heard>>;

fn tap(pad: &gst::Pad) -> Tap {
    let heard = Tap::default();
    let seen = Arc::clone(&heard);
    pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let (Ok(map), Ok(mut heard), Some(pts)) =
            (buffer.map_readable(), seen.lock(), buffer.pts())
        else {
            return gst::PadProbeReturn::Ok;
        };
        let caps = pad.current_caps();
        let structure = caps.as_ref().and_then(|caps| caps.structure(0));
        let format = structure.and_then(|s| s.get::<&str>("format").ok());
        let channels = structure
            .and_then(|s| s.get::<i32>("channels").ok())
            .and_then(|c| usize::try_from(c).ok())
            .unwrap_or(1)
            .max(1);
        let data = map.as_slice();
        let samples: Vec<f32> = match format {
            Some("S16LE") => data
                .as_chunks::<2>()
                .0
                .iter()
                .step_by(channels)
                .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
                .collect(),
            Some("S32LE") => data
                .as_chunks::<4>()
                .0
                .iter()
                .step_by(channels)
                .map(|b| (f64::from(i32::from_le_bytes(*b)) / 2_147_483_648.0) as f32)
                .collect(),
            Some("F32LE") => data
                .as_chunks::<4>()
                .0
                .iter()
                .step_by(channels)
                .map(|b| f32::from_le_bytes(*b))
                .collect(),
            Some("F64LE") => data
                .as_chunks::<8>()
                .0
                .iter()
                .step_by(channels)
                .map(|b| f64::from_le_bytes(*b) as f32)
                .collect(),
            other => {
                heard.unread = Some(format!("{other:?}"));
                Vec::new()
            }
        };
        let gap = buffer.flags().contains(gst::BufferFlags::GAP);
        heard.buffers.push((pts.nseconds(), samples, gap));
        gst::PadProbeReturn::Ok
    });
    heard
}

/// Every sample of `tap` with its stream time, from `from` to `to`. Fails on a
/// gap or an overlap between the buffers.
fn samples(tap: &Tap, what: &str, from: u64, to: u64) -> Vec<(u64, f32)> {
    let heard = tap.lock().unwrap();
    assert_eq!(
        heard.unread, None,
        "{what}: a format the test does not read"
    );
    let mut out = Vec::new();
    let mut next: Option<u64> = None;
    for (pts, buffer, _) in &heard.buffers {
        let end = pts + buffer.len() as u64 * 1_000_000_000 / 48_000;
        if end > from && *pts < to {
            if let Some(next) = next {
                assert!(
                    pts.abs_diff(next) < 1_000_000,
                    "{what}: a buffer at {pts} ns where {next} ns was due"
                );
            }
            out.extend(
                buffer
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (pts + i as u64 * 1_000_000_000 / 48_000, *s)),
            );
        }
        next = Some(end);
    }
    assert!(!out.is_empty(), "{what}: no audio from {from} to {to}");
    out
}

fn wait_for_stream_time(tap: &Tap, time: u64) {
    wait_until("the bus to reach a stream time", || {
        tap.lock()
            .unwrap()
            .buffers
            .last()
            .is_some_and(|(pts, _, _)| *pts > time)
    });
}

/// What `tap` holds in the buffers from `from` to `to`, to tell a hole in a
/// sounding send from a missing ramp. Zeros are exact, and are counted after
/// the first audible sample. Never fails.
fn holes(tap: &Tap, write: u64, from: u64, to: u64) -> String {
    let heard = tap.lock().unwrap();
    let (mut count, mut buffers, mut gaps, mut gaps_after) = (0u64, 0u32, 0u32, 0u32);
    let (mut zeros, mut run, mut run_at) = (0u64, 0u64, 0u64);
    let (mut longest, mut longest_at) = (0u64, 0u64);
    let mut audible = false;
    let mut last: Option<f32> = None;
    let mut step = 0.0_f32;
    for (pts, buffer, gap) in &heard.buffers {
        let end = pts + buffer.len() as u64 * 1_000_000_000 / 48_000;
        if end <= from || *pts >= to {
            continue;
        }
        buffers += 1;
        if *gap {
            gaps += 1;
            gaps_after += u32::from(audible);
        }
        for (i, &sample) in buffer.iter().enumerate() {
            count += 1;
            if let Some(last) = last.replace(sample) {
                step = step.max((sample - last).abs());
            }
            if audible && sample == 0.0 {
                if run == 0 {
                    run_at = pts + i as u64 * 1_000_000_000 / 48_000;
                }
                zeros += 1;
                run += 1;
                if run > longest {
                    (longest, longest_at) = (run, run_at);
                }
            } else {
                run = 0;
            }
            audible |= sample.abs() > AUDIBLE;
        }
    }
    let longest = match longest {
        0 => "no run of zeros".to_string(),
        n => format!(
            "longest run of zeros {n} at {} us after the write",
            (longest_at as i64 - write as i64) / 1000
        ),
    };
    format!(
        "{count} samples, {zeros} zeros after the first audible one, {longest}, \
         {gaps} of {buffers} buffers GAP ({gaps_after} after the first audible sample), \
         largest step {step}"
    )
}

/// Writes the line of one opening or closing step to the CI log, also of a
/// passing test, and returns the counts for the message of a failed assertion.
fn report_step(what: &str, edge: &str, bus: &Tap, sent: &Tap, write: u64) -> String {
    let (from, to) = (write - 100_000_000, write + 600_000_000);
    let counts = format!(
        "bus: {}; send: {}",
        holes(bus, write, from, to),
        holes(sent, write, from, to)
    );
    let _ = writeln!(std::io::stderr(), "idle send {what}, {edge}: {counts}");
    counts
}

/// Where the largest step is, for the message of a failed assertion: its
/// stream time after `from` and the samples around it.
fn step_report(samples: &[(u64, f32)], from: u64) -> String {
    let at = samples
        .windows(2)
        .enumerate()
        .max_by(|(_, a), (_, b)| (a[1].1 - a[0].1).abs().total_cmp(&(b[1].1 - b[0].1).abs()))
        .map_or(0, |(i, _)| i);
    let around: Vec<f32> = samples[at.saturating_sub(4)..(at + 6).min(samples.len())]
        .iter()
        .map(|(_, s)| *s)
        .collect();
    let time = samples.get(at).map_or(from, |(t, _)| *t);
    format!(
        "{} at {} us after the write, sample {at} of the window: {around:?}",
        largest_step(samples),
        (time as i64 - from as i64) / 1000
    )
}

fn largest_step(samples: &[(u64, f32)]) -> f32 {
    samples
        .windows(2)
        .map(|w| (w[1].1 - w[0].1).abs())
        .fold(0.0, f32::max)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_send_opened_live_is_heard_at_once_without_a_click() {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    // Group 1 is muted after the point it is heard at, so that routing the
    // channel to it does not add to Main.
    let flow = mixer_flow(
        properties(&[
            ("num_channels", PV::UInt(1)),
            ("num_groups", PV::UInt(1)),
            ("num_aux_buses", PV::UInt(1)),
            ("group1_mute", PV::Bool(true)),
            ("dsp_backend", PV::String("stromdsp".to_string())),
        ]),
        1,
    );
    let mut started = Started::build(&flow, EventBroadcaster::with_capacity(16));
    let main = tap(&started.pad("mix:main_level", "sink"));
    let group = tap(&started.pad("mix:group0_volume", "sink"));
    let aux = tap(&started.pad("mix:aux0_volume", "sink"));
    let solo = tap(&started.pad("mix:solo_to_mon", "sink"));
    // What each send's `volume` passes on, ahead of its queue and its bus.
    let group_sent = tap(&started.pad("mix:to_grp0_vol_0", "src"));
    let aux_sent = tap(&started.pad("mix:aux_send_0_0", "src"));
    let solo_sent = tap(&started.pad("mix:pfl_volume_0", "src"));
    started.manager.start().expect("start the flow");
    wait_for_stream_time(&main, 1_500_000_000);
    let start = started.running_time();
    let latency = started.min_latency("main");
    // A gate must not make the channel renegotiate: that stalls it, and the
    // bus then cuts off the start of the send, only on some runs.
    let reconfigures: Vec<_> = ["mix:to_grp0_vol_0", "mix:aux_send_0_0"]
        .into_iter()
        .map(|send| (send, count_reconfigures(&started.pad(send, "sink"))))
        .collect();

    // The group and the aux bus again and again: a bus pad that has been closed
    // resumes differently from one that never had data, and a ramp lost at the
    // gate does not show on every opening.
    let group_send = ("mix:to_grp0_vol_0", &group, &group_sent, "group");
    let aux_send = ("mix:aux_send_0_0", &aux, &aux_sent, "aux");
    let solo_send = ("mix:pfl_volume_0", &solo, &solo_sent, "solo");
    let mut steps = vec![group_send, aux_send, solo_send];
    for _ in 0..REOPENS {
        steps.push(group_send);
        steps.push(aux_send);
    }
    for (round, (send, bus, sent, what)) in steps.into_iter().enumerate() {
        let what = &format!("{what}, step {round}");
        let opened = started.running_time();
        started.set_volume(send, 1.0);
        wait_for_stream_time(bus, opened + 700_000_000);
        let counts = report_step(what, "opening", bus, sent, opened);
        let around = samples(bus, what, opened - 100_000_000, opened + 600_000_000);
        let first = around
            .iter()
            .find(|(_, s)| s.abs() > AUDIBLE)
            .unwrap_or_else(|| panic!("{what}: the send was never heard"))
            .0;
        assert!(
            first <= opened + HEARD_WITHIN,
            "{what}: heard {} ms after it was opened",
            (first - opened) / 1_000_000
        );
        assert!(
            largest_step(&around) <= MAX_STEP,
            "{what}: opening stepped by {}; {counts}",
            step_report(&around, opened)
        );

        // Longer than `discont-wait`, so a late resync would show.
        std::thread::sleep(Duration::from_millis(500));

        let closed = started.running_time();
        started.set_volume(send, 0.0);
        wait_for_stream_time(bus, closed + 700_000_000);
        let counts = report_step(what, "closing", bus, sent, closed);
        let around = samples(bus, what, closed - 100_000_000, closed + 600_000_000);
        assert!(
            largest_step(&around) <= MAX_STEP,
            "{what}: closing stepped by {}; {counts}",
            step_report(&around, closed)
        );
        assert!(
            around
                .iter()
                .filter(|(t, _)| *t > closed + HEARD_WITHIN)
                .all(|(_, s)| s.abs() < 0.001),
            "{what}: still heard after it was closed"
        );
    }

    for (send, events) in &reconfigures {
        assert_eq!(
            events.load(Ordering::Relaxed),
            0,
            "{send}: opening and closing it sent RECONFIGURE upstream"
        );
    }

    let end = started.running_time();
    wait_for_stream_time(&main, end + 100_000_000);
    let programme = samples(&main, "Main", start, end);
    let levels: Vec<f64> = programme
        .as_chunks::<2400>()
        .0
        .iter()
        .map(|window| {
            let squares: f64 = window.iter().map(|(_, s)| f64::from(*s).powi(2)).sum();
            10.0 * (squares / window.len() as f64).log10()
        })
        .collect();
    assert!(
        levels.iter().all(|db| (db - levels[0]).abs() <= 0.5),
        "Main moved from {} dB: {levels:?}",
        levels[0]
    );
    assert!(largest_step(&programme) <= MAX_STEP, "Main stepped");
    assert_eq!(started.min_latency("main"), latency, "Main's latency moved");
}

/// CPU time of the streaming threads of a 12 channel mixer with live tones and
/// nothing assigned, in clock ticks over `MEASURE`. Only this pipeline's
/// threads are counted, as other tests run beside this one.
#[cfg(target_os = "linux")]
fn streaming_thread_ticks(buses: u64) -> u64 {
    use std::collections::BTreeSet;
    const MEASURE: Duration = Duration::from_secs(5);

    let built = strom::blocks::builtin::mixer::MixerBuilder
        .build(
            "mix",
            &properties(&[
                ("num_channels", PV::UInt(12)),
                ("num_groups", PV::UInt(buses)),
                ("num_aux_buses", PV::UInt(buses)),
            ]),
            &common::block::context(),
        )
        .expect("mixer builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);
    for channel in 0..12 {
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
    pipeline
        .set_state(gst::State::Null)
        .expect("stop the mixer");
    used
}

/// A measurement, not a guard: it prints what idle groups and aux buses cost.
#[cfg(target_os = "linux")]
#[test]
fn cpu_time_of_idle_buses_is_reported() {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    for run in 1..=3 {
        let without = streaming_thread_ticks(0);
        let with = streaming_thread_ticks(2);
        let _ = writeln!(
            std::io::stderr(),
            "mixer idle buses CPU, 12 channels, 5 s, run {run}: no groups or aux {without} \
             ticks, 2 groups and 2 aux {with} ticks (1 tick = 10 ms)"
        );
        assert!(with > 0, "no CPU time was read from the streaming threads");
    }
}
