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
//! A return consumer that ends is covered by
//! `audio_mixer_output_containment_test`.

use crate::common;
use crate::common::bounded::run_bounded;
use crate::vision_mixer_input_format::{elem, link};

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::blocks::BlockBuilder;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::block::{BlockInstance, Position};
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

/// Sum of squares and number of the samples seen since the last reset.
type Meter = Arc<Mutex<(f64, u64)>>;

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
                    for bytes in map.as_slice().as_chunks::<4>().0 {
                        let value = f32::from_le_bytes(*bytes);
                        seen.0 += f64::from(value) * f64::from(value);
                        seen.1 += 1;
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

/// Wait until every return holds the sum of its channels in `expected` for two
/// windows in a row.
fn wait_for_sums(meters: &[Meter; 3], expected: [&[usize]; 3], step: &str) {
    let deadline = Instant::now() + DEADLINE;
    let mut matched = 0;
    while matched < 2 {
        for meter in meters {
            *meter.lock().unwrap() = (0.0, 0);
        }
        std::thread::sleep(WINDOW);
        let levels: Vec<(f64, u64)> = meters
            .iter()
            .map(|meter| {
                let (squares, samples) = *meter.lock().unwrap();
                (10.0 * (squares / samples.max(1) as f64).log10(), samples)
            })
            .collect();
        let all = levels
            .iter()
            .zip(expected)
            .all(|((db, samples), channels)| {
                *samples > 0 && (db - sum_db(channels)).abs() < TOLERANCE_DB
            });
        matched = if all { matched + 1 } else { 0 };
        assert!(
            Instant::now() < deadline,
            "{step}: returns did not reach the expected sums {:?} dB; (dB, samples): {levels:?}",
            expected.map(sum_db)
        );
    }
}

/// Write the block property `name` on the running flow, on the element the
/// block definition maps it to.
fn set(manager: &PipelineManager, name: &str, on: bool) {
    let definition = strom::blocks::builtin::mixer::get_blocks().remove(0);
    let property = definition
        .exposed_properties
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("the mixer has no property {name}"));
    let value = match property.mapping.transform.as_deref() {
        Some("bool_to_volume") => PV::Float(if on { 1.0 } else { 0.0 }),
        _ => PV::Bool(on),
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
    let meters = [
        meter(&pipeline, "ret1"),
        meter(&pipeline, "ret2"),
        meter(&pipeline, "ret3"),
    ];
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
