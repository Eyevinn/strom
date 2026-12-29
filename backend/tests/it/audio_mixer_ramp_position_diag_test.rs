//! Diagnostic for #2086: what the `volume` element of a written control does
//! around the first write after a start.
//!
//! The step `audio_mixer_returns_test` sometimes finds there is the size of the
//! whole change, at a source buffer boundary: one buffer left `volume` at the
//! old value and the next at the target. So the 20 ms ramp, laid out from the
//! element's position, had ended before the first buffer that took it. This
//! records, on the same flow and writes, the position the write read and, for
//! each buffer around it, the position while the buffer is in `volume` and the
//! gain the buffer left with. Each write prints one line to stderr. It does not
//! judge the audio: `audio_mixer_returns_test` does.

use crate::common;
use crate::common::bounded::run_bounded;
use crate::vision_mixer_input_format::{elem, link};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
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
    "tee",
    "queue",
    "appsink",
];

/// Amplitude and frequency of each channel's tone, as in the step test.
const TONES: [(f64, f64); 3] = [(0.05, 300.0), (0.25, 200.0), (0.35, 100.0)];

/// The smallest input sample a gain is worked out from.
const MIN_INPUT: f64 = 0.05;

/// The buffers reported: those that reached `volume` this long around a write.
const REPORT_BEFORE_MS: f64 = 50.0;
const REPORT_AFTER_MS: f64 = 100.0;

/// What one buffer's passage through `volume` looked like.
struct Passage {
    pts: Option<gst::ClockTime>,
    duration: Option<gst::ClockTime>,
    /// The sink pad: when, the element's position and the running time.
    arrived: Reading,
    /// The first and last input sample of at least `MIN_INPUT`, by index. The
    /// values are copied: `volume` may write its output over its input.
    first: Option<(usize, f64)>,
    last: Option<(usize, f64)>,
    left: Option<Left>,
}

/// The same buffer on the src pad.
struct Left {
    reading: Reading,
    first_gain: Option<f64>,
    last_gain: Option<f64>,
    gap: bool,
}

#[derive(Clone, Copy)]
struct Reading {
    at: Instant,
    position: Option<gst::ClockTime>,
    running_time: Option<gst::ClockTime>,
}

type Passages = Arc<Mutex<Vec<Passage>>>;

fn read(element: &gst::Element) -> Reading {
    Reading {
        at: Instant::now(),
        position: element.query_position::<gst::ClockTime>(),
        running_time: element.current_running_time(),
    }
}

/// The samples of `buffer` on `pad`, all channels interleaved. Empty for a
/// format not read here.
fn samples(pad: &gst::Pad, buffer: &gst::BufferRef) -> Vec<f64> {
    let caps = pad.current_caps();
    let format = caps
        .as_ref()
        .and_then(|caps| caps.structure(0))
        .and_then(|s| s.get::<&str>("format").ok());
    let Ok(map) = buffer.map_readable() else {
        return Vec::new();
    };
    let data = map.as_slice();
    match format {
        Some("F32LE") => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f64::from(f32::from_le_bytes(*bytes)))
            .collect(),
        Some("F64LE") => data
            .as_chunks::<8>()
            .0
            .iter()
            .map(|bytes| f64::from_le_bytes(*bytes))
            .collect(),
        Some("S16LE") => data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| f64::from(i16::from_le_bytes(*bytes)) / 32768.0)
            .collect(),
        Some("S32LE") => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f64::from(i32::from_le_bytes(*bytes)) / 2_147_483_648.0)
            .collect(),
        _ => Vec::new(),
    }
}

/// Record every buffer that goes into and out of `volume`. Probes, because only
/// they run on the streaming thread while a buffer is at the element.
fn watch(volume: &gst::Element) -> Passages {
    let passages = Passages::default();

    let seen = Arc::clone(&passages);
    volume
        .static_pad("sink")
        .expect("volume has a sink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data else {
                return gst::PadProbeReturn::Ok;
            };
            let Some(element) = pad.parent_element() else {
                return gst::PadProbeReturn::Ok;
            };
            let arrived = read(&element);
            let input = samples(pad, buffer);
            let loud = |index: &usize| input[*index].abs() >= MIN_INPUT;
            let first = (0..input.len()).find(loud).map(|i| (i, input[i]));
            let last = (0..input.len()).rev().find(loud).map(|i| (i, input[i]));
            if let Ok(mut seen) = seen.lock() {
                seen.push(Passage {
                    pts: buffer.pts(),
                    duration: buffer.duration(),
                    arrived,
                    first,
                    last,
                    left: None,
                });
            }
            gst::PadProbeReturn::Ok
        });

    let seen = Arc::clone(&passages);
    volume
        .static_pad("src")
        .expect("volume has a src pad")
        .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data else {
                return gst::PadProbeReturn::Ok;
            };
            let Some(element) = pad.parent_element() else {
                return gst::PadProbeReturn::Ok;
            };
            let reading = read(&element);
            let output = samples(pad, buffer);
            let gap = buffer.flags().contains(gst::BufferFlags::GAP);
            let Ok(mut seen) = seen.lock() else {
                return gst::PadProbeReturn::Ok;
            };
            let passage = seen.iter_mut().rev().find(|p| p.pts == buffer.pts());
            if let Some(passage) = passage {
                let gain_at = |(index, input): (usize, f64)| output.get(index).map(|o| o / input);
                passage.left = Some(Left {
                    reading,
                    first_gain: passage.first.and_then(gain_at),
                    last_gain: passage.last.and_then(gain_at),
                    gap,
                });
            }
            gst::PadProbeReturn::Ok
        });

    passages
}

fn ms(time: Option<gst::ClockTime>) -> String {
    match time {
        Some(time) => format!("{:.2}", time.nseconds() as f64 / 1e6),
        None => "-".to_string(),
    }
}

fn gain(gain: Option<f64>) -> String {
    match gain {
        Some(gain) => format!("{gain:.4}"),
        None => "-".to_string(),
    }
}

/// Milliseconds from `from` to `to`, negative if `to` is earlier.
fn since(from: Instant, to: Instant) -> f64 {
    let after = to.saturating_duration_since(from);
    let before = from.saturating_duration_since(to);
    (after.as_secs_f64() - before.as_secs_f64()) * 1e3
}

/// A reading as `time from the write/position/running time`, all in ms.
fn show(written: Instant, reading: Reading) -> String {
    let at = since(written, reading.at);
    let position = ms(reading.position);
    let running_time = ms(reading.running_time);
    format!("{at:+.3}/{position}/{running_time}")
}

/// The one line of a write. Each buffer is
/// `[pts+duration in <sink reading> out <src reading> gain first..last]`.
fn report(what: &str, before: Reading, after: Reading, passages: &[Passage]) {
    use std::io::Write;

    let written = before.at;
    let before = show(written, before);
    let after = show(written, after);
    let mut line = format!(
        "first ramp position diag: {what}; readings are ms from the write/position/running time; \
         before the write {before}, after it {after}; buffers"
    );
    for passage in passages {
        let at = since(written, passage.arrived.at);
        if !(-REPORT_BEFORE_MS..=REPORT_AFTER_MS).contains(&at) {
            continue;
        }
        let pts = ms(passage.pts);
        let duration = ms(passage.duration);
        let arrived = show(written, passage.arrived);
        line += &format!(" [{pts}+{duration} in {arrived}");
        match &passage.left {
            Some(left) => {
                let reading = show(written, left.reading);
                let first = gain(left.first_gain);
                let last = gain(left.last_gain);
                let flag = if left.gap { " GAP" } else { "" };
                line += &format!(" out {reading} gain {first}..{last}{flag}]");
            }
            None => line += " not out]",
        }
    }
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// The step test's flow: three live tones, each with a return, channel 2 on
/// programme through group 1 only.
fn mixer_flow() -> Flow {
    let properties: HashMap<String, PV> = [
        ("num_channels", PV::UInt(3)),
        ("num_groups", PV::UInt(1)),
        ("dsp_backend", PV::String("stromdsp".to_string())),
        ("ch1_return", PV::Bool(true)),
        ("ch2_return", PV::Bool(true)),
        ("ch3_return", PV::Bool(true)),
        ("ch2_to_main", PV::Bool(false)),
        ("ch2_to_grp1", PV::Bool(true)),
        ("group1_fader", PV::Float(1.0)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    let computed_external_pads =
        strom::blocks::builtin::mixer::MixerBuilder.get_external_pads(&properties);
    let mut flow = Flow::new("audio_mixer_ramp_position_diag");
    flow.blocks.push(BlockInstance {
        id: "mix".to_string(),
        block_definition_id: "builtin.mixer".to_string(),
        name: None,
        properties,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    });
    let appsink = || vec![("sync", PV::Bool(false)), ("async", PV::Bool(false))];
    for (index, (amplitude, frequency)) in TONES.iter().enumerate() {
        let channel = index + 1;
        let tone = format!("tone{channel}");
        let caps = format!("caps{channel}");
        let ret = format!("ret{channel}");
        flow.elements.push(elem(
            &tone,
            "audiotestsrc",
            vec![
                ("is-live", PV::Bool(true)),
                ("volume", PV::Float(*amplitude)),
                ("freq", PV::Float(*frequency)),
            ],
        ));
        let stereo = PV::String("audio/x-raw,rate=48000,channels=2".to_string());
        flow.elements
            .push(elem(&caps, "capsfilter", vec![("caps", stereo)]));
        flow.elements.push(elem(&ret, "appsink", appsink()));
        link(&mut flow, &format!("{tone}:src"), &format!("{caps}:sink"));
        link(
            &mut flow,
            &format!("{caps}:src"),
            &format!("mix:input_{channel}"),
        );
        link(
            &mut flow,
            &format!("mix:return_{channel}"),
            &format!("{ret}:sink"),
        );
    }
    flow.elements.push(elem("main", "appsink", appsink()));
    link(&mut flow, "mix:main_out", "main:sink");
    flow.elements.push(elem("group_queue", "queue", vec![]));
    flow.elements.push(elem("group", "appsink", appsink()));
    link(&mut flow, "mix:group_out_1", "group_queue:sink");
    link(&mut flow, "group_queue:src", "group:sink");
    flow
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

/// Start a fresh flow, write `name` on it once and report what the `volume`
/// element behind `name` did around the write.
fn record_one_write(name: &str, value: PV, run: u32, offset: Duration) {
    let definition = strom::blocks::builtin::mixer::get_blocks().remove(0);
    let property = definition
        .exposed_properties
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("the mixer has no property {name}"));
    let element_id = format!("mix:{}", property.mapping.element_id);
    let property_name = property.mapping.property_name.clone();
    let value = match (property.mapping.transform.as_deref(), value) {
        (Some("bool_to_volume"), PV::Bool(on)) => PV::Float(if on { 1.0 } else { 0.0 }),
        (_, value) => value,
    };

    let main_loop = gst::glib::MainLoop::new(None, false);
    let thread = {
        let ml = main_loop.clone();
        std::thread::spawn(move || ml.run())
    };
    let manager = common::manager::build_with(
        &mixer_flow(),
        EventBroadcaster::with_capacity(4096),
        std::env::temp_dir(),
    )
    .expect("build the mixer flow");
    let mut started = Started {
        manager,
        main_loop,
        thread: Some(thread),
    };
    let volume = started
        .manager
        .pipeline()
        .by_name(&element_id)
        .unwrap_or_else(|| panic!("no element {element_id}"));
    let passages = watch(&volume);
    let runtime = tokio::runtime::Handle::current();
    let started = run_bounded(move |progress| {
        let _runtime = runtime.enter();
        progress.at("start the flow");
        started.manager.start().expect("start the flow");
        started
    });

    // The step test's timing: its first write is this long after the start.
    std::thread::sleep(Duration::from_secs(1) + offset);
    passages.lock().unwrap().clear();
    std::thread::sleep(Duration::from_millis(300));

    let before = read(&volume);
    started
        .manager
        .update_element_property(&element_id, &property_name, &value, None)
        .unwrap_or_else(|e| panic!("write {name}: {e}"));
    let after = read(&volume);
    std::thread::sleep(Duration::from_millis(500));

    let passages = passages.lock().unwrap();
    let what = format!(
        "{name} on {element_id}, run {run}, offset {} us",
        offset.as_micros()
    );
    report(&what, before, after, &passages);
    let out = passages.iter().filter(|p| p.left.is_some());
    let seen_before = out.clone().any(|p| p.arrived.at < before.at);
    let seen_after = out.clone().any(|p| p.arrived.at > after.at);
    assert!(seen_before, "{what}: no buffer recorded before the write");
    assert!(seen_after, "{what}: no buffer recorded after the write");
}

/// Records the first write after a start, for the two controls #2086 failed
/// on, at the step test's offsets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_volume_position_around_a_first_write_is_reported() {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(ELEMENTS) {
        return;
    }
    let writes = [
        ("ch3_to_main", PV::Bool(false)),
        ("ch3_fader", PV::Float(0.25)),
    ];
    for (name, value) in writes {
        for run in 0..4_u32 {
            let offset = Duration::from_micros(2700) * run;
            record_one_write(name, value.clone(), run, offset);
        }
    }
}
