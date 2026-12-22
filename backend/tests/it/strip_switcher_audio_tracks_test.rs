//! Strip Switcher `audio_out_tracks` end to end (#1674): a replay player on a
//! source with three AAC tracks, through the switcher, to an MPEG-TS/SRT
//! Output with `num_audio_tracks: 3`, which encodes each track with an AAC
//! encoder of its own. A receiver reads the stream and names each track by
//! its tone, per PID.

use crate::common;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::mediaplayer::replay::timeline;
use strom::events::EventBroadcaster;
use strom_types::{BlockInstance, Flow, PropertyValue as PV};

/// The tone of each of the source's tracks, Hz.
const HZ: [u32; 3] = [500, 900, 1300];
const TRACKS: usize = HZ.len();
/// The output's audio PIDs: the video is on 0x41, audio track `k` on
/// `0x42 + k`.
const AUDIO_PIDS: [u32; TRACKS] = [0x42, 0x43, 0x44];

const REQUIRED: &[&str] = &[
    "videotestsrc",
    "audiotestsrc",
    "x264enc",
    "h264parse",
    "avdec_h264",
    "avenc_aac",
    "avdec_aac",
    "aacparse",
    "mpegtsmux",
    "tsdemux",
    "srtsink",
    "srtsrc",
    "compositor",
    "input-selector",
    "videoconvert",
    "videoscale",
    "videorate",
    "audioconvert",
    "audioresample",
    "fakesink",
    "appsink",
];

const BASE: i64 = 1_800_000_000_000_000_000;
const SEGMENTS: i64 = 60;

/// One second of H.264 and one AAC track per tone of [`HZ`] in MPEG-TS.
fn object() -> Vec<u8> {
    let audio: String = HZ
        .iter()
        .enumerate()
        .map(|(k, hz)| {
            format!(
                "audiotestsrc num-buffers=47 samplesperbuffer=1024 freq={hz} volume=0.2 ! \
                 audio/x-raw,rate=48000,channels=2 ! avenc_aac ! aacparse ! m.sink_{} ",
                AUDIO_PIDS[k]
            )
        })
        .collect();
    let description = format!(
        "videotestsrc num-buffers=25 ! video/x-raw,width=320,height=240,framerate=25/1 ! \
         x264enc tune=zerolatency key-int-max=25 ! h264parse ! m.sink_65 \
         mpegtsmux name=m ! appsink name=sink sync=false {audio}"
    );
    let pipeline = gst::parse::launch(&description)
        .expect("source pipeline")
        .downcast::<gst::Pipeline>()
        .expect("a pipeline");
    let sink = pipeline
        .by_name("sink")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .expect("appsink");
    pipeline
        .set_state(gst::State::Playing)
        .expect("source runs");
    let mut out = Vec::new();
    while let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_seconds(10)) {
        let buffer = sample.buffer().expect("buffer");
        out.extend_from_slice(&buffer.map_readable().expect("readable"));
    }
    let _ = pipeline.set_state(gst::State::Null);
    assert!(!out.is_empty(), "no source object");
    out
}

/// A segment directory `root/three` of [`SEGMENTS`] seconds.
fn write_source(root: &Path) {
    let object = object();
    let dir = root.join("three");
    std::fs::create_dir_all(&dir).unwrap();
    let mut segments = Vec::new();
    for i in 0..SEGMENTS {
        let name = format!("seg_{}.ts", i);
        std::fs::write(dir.join(&name), &object).unwrap();
        segments.push(serde_json::json!({
            "object": name,
            "start_ns": BASE + i * 1_000_000_000,
            "end_ns": BASE + (i + 1) * 1_000_000_000,
        }));
    }
    let index = serde_json::json!({
        "container": "video/mp2t",
        "codec": "video/h264",
        "frame_rate": {"numerator": 25, "denominator": 1},
        "absolute_time": true,
        "segments": segments,
    });
    std::fs::write(dir.join("index.json"), index.to_string()).unwrap();
}

fn block(id: &str, definition: &str, properties: &[(&str, PV)]) -> BlockInstance {
    let properties: HashMap<String, PV> = properties
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    let computed_external_pads = strom::blocks::builtin::get_builder(definition)
        .and_then(|builder| builder.get_external_pads(&properties));
    BlockInstance {
        id: id.to_string(),
        block_definition_id: definition.to_string(),
        name: None,
        properties,
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    }
}

fn element(id: &str, ty: &str, properties: &[(&str, PV)]) -> strom_types::Element {
    strom_types::Element {
        id: id.to_string(),
        element_type: ty.to_string(),
        properties: properties
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    }
}

/// Player, switcher and MPEG-TS/SRT Output listening on `port`.
fn flow(port: u16) -> Flow {
    let mut flow = Flow::new("strip switcher audio tracks");
    let tracks = PV::UInt(TRACKS as u64);
    flow.blocks.push(block(
        "player",
        "builtin.media_player",
        &[
            ("mode", PV::String("timeline".to_string())),
            ("source", PV::String("three".to_string())),
            ("group", PV::String("g".to_string())),
            ("audio", PV::Bool(true)),
            ("audio_out_tracks", tracks.clone()),
        ],
    ));
    flow.blocks.push(block(
        "sw",
        "builtin.strip_switcher",
        &[
            ("num_inputs", PV::UInt(1)),
            ("backend", PV::String("cpu".to_string())),
            ("pgm_resolution", PV::String("320x180".to_string())),
            ("audio", PV::Bool(true)),
            ("audio_out_tracks", tracks.clone()),
        ],
    ));
    flow.blocks.push(block(
        "out",
        "builtin.mpegtssrt_output",
        &[
            ("num_audio_tracks", tracks),
            (
                "srt_uri",
                PV::String(format!("srt://127.0.0.1:{port}?mode=listener")),
            ),
            ("wait_for_connection", PV::Bool(false)),
        ],
    ));
    flow.elements.push(element(
        "enc",
        "x264enc",
        &[
            ("tune", PV::String("zerolatency".to_string())),
            ("key-int-max", PV::UInt(25)),
        ],
    ));
    // The outputs the test does not read.
    for id in ["strip_sink", "sum_sink"] {
        flow.elements.push(element(
            id,
            "fakesink",
            &[("sync", PV::Bool(false)), ("async", PV::Bool(false))],
        ));
    }
    let mut links: Vec<(String, String)> = [
        ("player:video_out", "sw:video_in_0"),
        ("player:audio_out", "sw:audio_in_0"),
        ("sw:pgm_out", "enc:sink"),
        ("enc:src", "out:video_in"),
        ("sw:strip_out", "strip_sink:sink"),
        ("sw:audio_pgm_out", "sum_sink:sink"),
    ]
    .iter()
    .map(|(from, to)| (from.to_string(), to.to_string()))
    .collect();
    for k in 0..TRACKS {
        let from = format!("player:audio_out_{k}");
        links.push((from, format!("sw:audio_in_0_{k}")));
        let from = format!("sw:audio_pgm_out_{k}");
        links.push((from, format!("out:audio_in_{k}")));
    }
    for (from, to) in links {
        flow.links.push(strom_types::Link { from, to });
    }
    flow
}

/// The decoded audio of each PID the receiver found.
type Sinks = Arc<Mutex<BTreeMap<u32, gst_app::AppSink>>>;

/// An SRT caller on `port` that decodes every audio stream of the program.
fn receiver(port: u16) -> (gst::Pipeline, Sinks) {
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("srtsrc")
        .property("uri", format!("srt://127.0.0.1:{port}?mode=caller"))
        .build()
        .expect("srtsrc");
    let demux = gst::ElementFactory::make("tsdemux")
        .build()
        .expect("tsdemux");
    pipeline.add_many([&src, &demux]).unwrap();
    src.link(&demux).unwrap();
    let sinks: Sinks = Arc::default();
    let found = sinks.clone();
    let weak = pipeline.downgrade();
    demux.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let name = pad.name();
        // `audio_<program>_<pid in hex>`; anything else is the video.
        let pid = name
            .starts_with("audio_")
            .then(|| name.rsplit('_').next())
            .flatten()
            .and_then(|hex| u32::from_str_radix(hex, 16).ok());
        let description = match pid {
            Some(_) => {
                "queue ! aacparse ! avdec_aac ! audioconvert ! \
                 audio/x-raw,format=F32LE,rate=48000,channels=2,layout=interleaved ! \
                 appsink name=out sync=false async=false"
            }
            None => "queue ! fakesink sync=false async=false",
        };
        let Ok(bin) = gst::parse::bin_from_description(description, true) else {
            return;
        };
        if pipeline.add(&bin).is_err() || bin.sync_state_with_parent().is_err() {
            return;
        }
        if let Some(sink) = bin.static_pad("sink") {
            let _ = pad.link(&sink);
        }
        let appsink = bin
            .by_name("out")
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok());
        if let (Some(pid), Some(appsink)) = (pid, appsink) {
            found
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(pid, appsink);
        }
    });
    (pipeline, sinks)
}

/// The interleaved stereo samples waiting in `sink`.
fn drain(sink: &gst_app::AppSink) -> Vec<f32> {
    let mut got = Vec::new();
    while let Some(sample) = sink.try_pull_sample(gst::ClockTime::ZERO) {
        let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) else {
            continue;
        };
        got.extend(
            map.as_slice()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c)),
        );
    }
    got
}

/// The amplitude of `hz` in one channel, the mean over blocks of 100 ms (a
/// jump in the phase then only costs its own block).
fn amplitude(samples: &[f32], channel: usize, hz: u32) -> f64 {
    let x: Vec<f32> = samples.iter().skip(channel).step_by(2).copied().collect();
    let (whole, _) = x.as_chunks::<4_800>();
    let sum: f64 = whole
        .iter()
        .map(|block| {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (n, v) in block.iter().enumerate() {
                let w = std::f64::consts::TAU * f64::from(hz) * n as f64 / 48_000.0;
                re += f64::from(*v) * w.cos();
                im += f64::from(*v) * w.sin();
            }
            2.0 * re.hypot(im) / block.len() as f64
        })
        .sum();
    sum / whole.len().max(1) as f64
}

/// Whether both channels carry the tone `HZ[k]` and none of the others.
fn carries(samples: &[f32], k: usize) -> bool {
    (0..2).all(|c| {
        HZ.iter().enumerate().all(|(j, hz)| {
            let a = amplitude(samples, c, *hz);
            if j == k {
                (0.15..0.25).contains(&a)
            } else {
                a < 0.03
            }
        })
    })
}

/// Stops the receiver when the test ends, also when it panics.
struct StopOnDrop(gst::Pipeline);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(srt)]
async fn three_replay_tracks_go_through_the_switcher_to_three_srt_audio_streams() {
    gst::init().expect("gstreamer init");
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    write_source(root.path());
    let port = common::listener_port();
    let flow = flow(port);
    let mut sender = common::manager::build_with(
        &flow,
        EventBroadcaster::with_capacity(64),
        root.path().to_path_buf(),
    )
    .expect("flow builds");
    let bus = sender.pipeline().bus().expect("pipeline bus");
    let errors = common::bus::watch_errors(&bus);
    sender.start().expect("flow starts");

    // Play from the start at 1x, once the player has its source.
    let group = timeline::get(flow.id, "g").expect("the player's group");
    let start = (BASE + 500_000_000).to_string();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let seek = serde_json::json!({"cmd": "seek", "to": {"t": start}, "speed": 1.0});
        let applied = group.apply(timeline::parse_command(seek).expect("command"));
        match applied {
            Ok(_) => break,
            Err(e) => assert!(Instant::now() < deadline, "seek refused: {:?}", e),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // Let every track reach the muxer before the receiver reads the PMT.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let (rx, sinks) = receiver(port);
    let stop_receiver = StopOnDrop(rx.clone());
    rx.set_state(gst::State::Playing).expect("receiver starts");

    let deadline = Instant::now() + Duration::from_secs(30);
    let (pids, ok) = loop {
        let current = || -> Vec<(u32, gst_app::AppSink)> {
            sinks
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .map(|(pid, sink)| (*pid, sink.clone()))
                .collect()
        };
        for (_, sink) in current() {
            drain(&sink);
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let heard: Vec<(u32, Vec<f32>)> = current()
            .iter()
            .map(|(pid, sink)| (*pid, drain(sink)))
            .collect();
        let pids: Vec<u32> = heard.iter().map(|(pid, _)| *pid).collect();
        let ok = pids == AUDIO_PIDS
            && heard
                .iter()
                .enumerate()
                .all(|(k, (_, samples))| samples.len() >= 48_000 && carries(samples, k));
        if ok || Instant::now() >= deadline {
            break (pids, ok);
        }
    };
    let encoders = (0..TRACKS)
        .filter(|k| {
            sender
                .pipeline()
                .by_name(&format!("out:audio_encoder_{k}"))
                .is_some()
        })
        .count();
    let sender_errors: Vec<_> = errors.try_iter().collect();
    drop(stop_receiver);
    let _ = sender.stop();

    assert!(
        ok,
        "want tones {HZ:?} on PIDs {AUDIO_PIDS:?} in that order; audio PIDs {pids:?}, \
         sender errors: {sender_errors:?}"
    );
    assert_eq!(encoders, TRACKS, "one AAC encoder per track");
}
