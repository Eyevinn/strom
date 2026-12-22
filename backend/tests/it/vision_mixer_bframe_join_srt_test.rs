//! The beta setup of #1525, measured stage by stage.
//!
//! On the beta (GPU mixer on an L4) a B-frame SRT source joined `builtin.vision_mixer`
//! while input 1 had no caller. The recording had one 866 ms video hole at the join and
//! the Live Recorder logged "video 0 has been quiet". `vision_mixer_bframe_join_test.rs`
//! (#1541) did not see it: it feeds both inputs from `appsrc` and has no encoder and
//! no recorder. This test builds what the issue describes, through the real block
//! builders in a flow run by a real `PipelineManager`:
//!
//! - two `builtin.mpegtssrt_input` (`decode` true, `latency` 500), input 1 a listener
//!   that never gets a caller,
//! - `builtin.vision_mixer` on GL, 2 inputs, 1280x720 at 30 fps, block defaults,
//! - `builtin.videoenc` (software H.264), then `builtin.liverecorder`; input 0's audio
//!   goes through `audioconvert`, `avenc_aac` and `aacparse` into the recorder, as the
//!   flow of the issue has audio.
//!
//! A second pipeline is the SRT caller: test video through x264 with
//! `bframes=2 b-adapt=false key-int-max=30`, AAC, `mpegtsmux`, `srtsink`. It joins 5 s
//! after the flow started, as on the beta. It runs twice: with `superfast`, which makes
//! B-frames (asserted: PTS step back in decode order, `CLAUDE.md`, #1265), and with
//! `ultrafast`, the beta's setting, where the test only reports whether B-frames were
//! present. Two more cases (#1525): `bframes=0` at the defaults, report only, and the
//! B-frame sender with the mixer block's `min_upstream_latency` at 700 ms, which asserts
//! the limits below. The cases at the block defaults report the gap and do not assert
//! it away (maintainers' decision B on #1525: the hole at the defaults is accepted); they
//! assert that every stage gets a buffer after the join.
//!
//! Test-only buffer probes (a measurement: the stage where a gap first shows is what
//! the issue needs, and no product code reads these) record arrival time and PTS at
//! four points: the decoded video of input 0, the mixer's src pad, the video encoder's
//! src, and the recorder's video input. Every `BFRAME_BETA` line goes to the stderr
//! handle, which libtest does not capture, so a passing run still shows the numbers:
//! gaps per stage, the flow's latency before and after the join, every LATENCY message,
//! and the decoder factory that `decodebin` picked.
//!
//! "Has been quiet" is a log line of the recorder's keep-alive thread. The test does
//! not read the log: it asserts that no gap at the recorder's video input reaches the
//! keep-alive's `QUIET` limit (500 ms, `live_recorder/keepalive.rs`), which is when the
//! line is written.
//!
//! Runs with the SRT tests (`serial(srt)`, #1336) and the GL tests (`serial(gl)`,
//! #1095). Skipped on the macOS CI runner only (#1636, see `run`). The Linux CI job
//! sets `STROM_REQUIRE_GL`, so no GL context fails the test there. Without GL on
//! another host it returns with a notice.

use crate::common;
use crate::recorder;
use crate::vision_mixer_input_format::{elem, link, mixer_block, ready, Backend};

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom_types::{Flow, PropertyValue as PV};

/// Elements the test needs. A missing one fails the test: it would guard nothing.
const REQUIRED: &[&str] = &[
    "srtsrc",
    "srtsink",
    "decodebin",
    "tsdemux",
    "mpegtsmux",
    "x264enc",
    "h264parse",
    "avdec_h264",
    "avenc_aac",
    "aacparse",
    "avdec_aac",
    "isofmp4mux",
    "qtdemux",
    "videotestsrc",
    "audiotestsrc",
    "audioconvert",
    "audioresample",
    "queue",
    "filesrc",
    "fakesink",
];

const FPS: u64 = 30;
/// One frame interval at 30 fps.
const FRAME_INTERVAL: Duration = Duration::from_micros(1_000_000 / FPS);
/// How long after the flow started the SRT caller starts, as on the beta.
const JOIN_AFTER: Duration = Duration::from_secs(5);
/// How long the stages are watched, from the join.
const WATCH: Duration = Duration::from_secs(6);
/// Program buffers that must have passed before the join, so the GL start-up is not
/// counted as a stall.
const WARMUP_BUFFERS: usize = 5;
/// How much longer than one frame interval a gap may be, in PTS and, in the recording,
/// in sample time. A named CI tolerance (the issue's criterion is 34 ms, one frame):
/// room for a late frame or two on a loaded software-GL runner, far under the 866 ms
/// of the beta. Not measured yet: the `BFRAME_BETA` lines give the data to set it.
const TOLERANCE: Duration = Duration::from_millis(100);
/// The tolerance for gaps in arrival time. The macOS CI runner measured 647 ms of
/// arrival gap with a one-frame PTS gap on the model test (#1547, job 155983475552), so
/// it gets the value that test uses there. Revisit with these lines.
const ARRIVAL_TOLERANCE: Duration = if cfg!(target_os = "macos") {
    Duration::from_millis(700)
} else {
    TOLERANCE
};
/// The Live Recorder logs "has been quiet" after this long without a video buffer
/// (`QUIET` in `live_recorder/keepalive.rs`).
const RECORDER_QUIET: Duration = Duration::from_millis(500);
/// Recording samples in the first second are not counted (start-up).
const FILE_WARMUP: Duration = Duration::from_secs(1);
/// The whole run must end within this, or the test fails naming the call it was in.
const RUN_DEADLINE: Duration = Duration::from_secs(150);

/// Write a report line to the stderr handle (libtest captures `println!`).
fn report(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// A free UDP port on 127.0.0.1, different from `not`.
fn srt_port(not: Option<u16>) -> u16 {
    loop {
        let port = common::free_udp_port();
        if Some(port) != not {
            return port;
        }
    }
}

fn block(id: &str, definition: &str, props: Vec<(&str, PV)>) -> strom_types::BlockInstance {
    strom_types::BlockInstance {
        id: id.to_string(),
        block_definition_id: definition.to_string(),
        name: None,
        properties: props.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    }
}

fn srt_input(id: &str, port: u16, audio_tracks: u64) -> strom_types::BlockInstance {
    block(
        id,
        "builtin.mpegtssrt_input",
        vec![
            (
                "srt_uri",
                PV::String(format!("srt://:{port}?mode=listener")),
            ),
            ("latency", PV::UInt(500)),
            ("decode", PV::Bool(true)),
            ("num_video_tracks", PV::UInt(1)),
            ("num_audio_tracks", PV::UInt(audio_tracks)),
        ],
    )
}

/// The flow of the issue: two SRT inputs into the GL mixer, program through the video
/// encoder into the Live Recorder.
///
/// `min_upstream_latency` is the vision mixer block's property of that name, in ms;
/// `None` leaves the block default.
fn beta_flow(tag: &str, port0: u16, port1: u16, min_upstream_latency: Option<u64>) -> Flow {
    let mut flow = Flow::new(format!("vm_beta_{tag}"));
    flow.blocks.push(srt_input("in0", port0, 1));
    flow.blocks.push(srt_input("in1", port1, 0));

    let mut mixer = mixer_block("vm", Backend::Gpu);
    mixer
        .properties
        .insert("pgm_resolution".into(), PV::String("1280x720".into()));
    mixer
        .properties
        .insert("pgm_framerate".into(), PV::String("30/1".into()));
    mixer
        .properties
        .insert("multiview_resolution".into(), PV::String("640x360".into()));
    if let Some(ms) = min_upstream_latency {
        mixer
            .properties
            .insert("min_upstream_latency".into(), PV::UInt(ms));
    }
    flow.blocks.push(mixer);

    flow.blocks.push(block(
        "enc",
        "builtin.videoenc",
        vec![
            ("codec", PV::String("h264".into())),
            ("encoder_preference", PV::String("software".into())),
            ("quality_preset", PV::String("ultrafast".into())),
            ("tune", PV::String("zerolatency".into())),
            ("keyframe_interval", PV::UInt(30)),
        ],
    ));
    flow.blocks.push(block(
        "rec",
        "builtin.liverecorder",
        vec![
            ("num_video_tracks", PV::UInt(1)),
            ("num_audio_tracks", PV::UInt(1)),
            ("output_dir", PV::String("recordings".into())),
            ("filename_prefix", PV::String("beta".into())),
        ],
    ));

    link(&mut flow, "in0:video_out", "vm:video_in_0");
    link(&mut flow, "in1:video_out", "vm:video_in_1");
    link(&mut flow, "vm:pgm_out", "enc:video_in");
    link(&mut flow, "enc:encoded_out", "rec:video_in_0");

    // Input 0's audio, encoded, into the recorder.
    for (id, ty) in [
        ("aconv", "audioconvert"),
        ("ares", "audioresample"),
        ("aenc", "avenc_aac"),
        ("aparse", "aacparse"),
    ] {
        flow.elements.push(elem(id, ty, vec![]));
    }
    link(&mut flow, "in0:audio_out_0", "aconv:sink");
    link(&mut flow, "aconv:src", "ares:sink");
    link(&mut flow, "ares:src", "aenc:sink");
    link(&mut flow, "aenc:src", "aparse:sink");
    link(&mut flow, "aparse:src", "rec:audio_in_0");

    // The multiview output has a consumer, as in a real flow.
    flow.elements.push(elem("mv_q", "queue", vec![]));
    flow.elements
        .push(elem("mv", "fakesink", vec![("sync", PV::Bool(false))]));
    link(&mut flow, "vm:multiview_out", "mv_q:sink");
    link(&mut flow, "mv_q:src", "mv:sink");
    flow
}

/// One buffer at a probe: when it arrived and its PTS.
type Seen = (Instant, Option<gst::ClockTime>);
type Log = Arc<Mutex<Vec<Seen>>>;

/// Record arrival time and PTS of every buffer that passes `pad`. Test only; the
/// closure holds the log and no GStreamer object.
fn record(pad: &gst::Pad, log: &Log) {
    let log = Arc::clone(log);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
        if let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data {
            log.lock().unwrap().push((Instant::now(), buffer.pts()));
        }
        gst::PadProbeReturn::Ok
    });
}

/// The pad `name` of the element `element` in `pipeline`.
fn pad_of(pipeline: &gst::Pipeline, element: &str, name: &str) -> gst::Pad {
    pipeline
        .by_name(element)
        .unwrap_or_else(|| panic!("{element} is not in the flow's pipeline"))
        .static_pad(name)
        .unwrap_or_else(|| panic!("{element} has no {name} pad"))
}

/// Like `pad_of`, but `None` when the pad is not there (a request pad of the mixer
/// that this build names differently must not fail a diagnostic).
fn pad_if_any(pipeline: &gst::Pipeline, element: &str, name: &str) -> Option<gst::Pad> {
    pipeline.by_name(element)?.static_pad(name)
}

/// The mixer's own view of its latency: the answer to a latency query on the element
/// and its `latency` and `min-upstream-latency` properties. Test only.
fn mixer_latency(pipeline: &gst::Pipeline) -> String {
    let Some(mixer) = pipeline.by_name("vm:mixer") else {
        return "no vm:mixer".to_string();
    };
    let mut query = gst::query::Latency::new();
    let answer = if mixer.query(&mut query) {
        let (live, min, max) = query.result();
        format!("live {live}, min {min:?}, max {max:?}")
    } else {
        "latency query not answered".to_string()
    };
    let property = |name: &str| {
        if mixer.find_property(name).is_some() {
            format!("{:?}", mixer.property_value(name))
        } else {
            "n/a".to_string()
        }
    };
    format!(
        "{answer}; latency property {}, min-upstream-latency property {}",
        property("latency"),
        property("min-upstream-latency")
    )
}

/// One line per element of the joining input's chain: every element whose path holds
/// `in0:` (`decodebin`'s children included) and the elements found by following the
/// sink pads' peers upstream from the mixer's `sink_0`. Each line is the answer to a
/// LATENCY query on the element's first src pad, and for `avdec_h264` also its
/// `max-threads` and `thread-type`. Test only; holds no GStreamer object beyond the call.
fn chain_latency(pipeline: &gst::Pipeline) -> Vec<String> {
    let mut chain: Vec<gst::Element> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut add = |element: gst::Element, chain: &mut Vec<gst::Element>| {
        let path = element.path_string().to_string();
        if !seen.contains(&path) {
            seen.push(path);
            chain.push(element);
        }
    };
    let mut walked = pipeline
        .by_name("vm:mixer")
        .and_then(|mixer| mixer.static_pad("sink_0"));
    for _ in 0..30 {
        let Some(element) = walked
            .take()
            .and_then(|pad| pad.peer())
            .and_then(|peer| peer.parent_element())
        else {
            break;
        };
        walked = element.sink_pads().into_iter().next();
        add(element, &mut chain);
    }
    for element in pipeline.iterate_recurse().into_iter().flatten() {
        if element.path_string().contains("in0:") {
            add(element, &mut chain);
        }
    }
    chain
        .iter()
        .map(|element| {
            let factory = element
                .factory()
                .map(|f| f.name().to_string())
                .unwrap_or_default();
            let answer = match element.src_pads().into_iter().next() {
                Some(pad) => {
                    let mut query = gst::query::Latency::new();
                    if pad.query(&mut query) {
                        let (live, min, max) = query.result();
                        let max = max.map_or("None".to_string(), |m| m.mseconds().to_string());
                        format!("live={live} min={} max={max}", min.mseconds())
                    } else {
                        "live=n/a min=n/a max=n/a (query not answered)".to_string()
                    }
                }
                None => "live=n/a min=n/a max=n/a (no src pad)".to_string(),
            };
            let threads = if factory == "avdec_h264" {
                let property = |name: &str| {
                    if element.find_property(name).is_some() {
                        format!("{:?}", element.property_value(name))
                    } else {
                        "n/a".to_string()
                    }
                };
                format!(
                    " max-threads={} thread-type={}",
                    property("max-threads"),
                    property("thread-type")
                )
            } else {
                String::new()
            };
            format!("{} {factory} {answer}{threads}", element.name())
        })
        .collect()
}

/// The buffers around the largest arrival gap of a stage, each as its arrival offset
/// after `from` and its PTS, to show whether the gap is followed by a burst (buffers
/// held and released late) or by a jump (buffers missing).
fn around_largest_gap(seen: &[Seen], from: Instant, until: Instant) -> String {
    let mut best: Option<(usize, Duration)> = None;
    for (i, pair) in seen.windows(2).enumerate() {
        if pair[1].0 < from || pair[1].0 > until {
            continue;
        }
        let gap = pair[1].0 - pair[0].0;
        if best.is_none_or(|(_, g)| gap > g) {
            best = Some((i, gap));
        }
    }
    let Some((i, gap)) = best else {
        return "no gap".to_string();
    };
    let at = |s: &Seen| {
        format!(
            "{:?}@{:?}",
            s.1.map(|p| Duration::from_nanos(p.nseconds())),
            s.0.saturating_duration_since(from)
        )
    };
    let first = i.saturating_sub(3);
    let last = (i + 12).min(seen.len() - 1);
    let list: Vec<String> = seen[first..=last].iter().map(at).collect();
    format!(
        "gap {gap:?} starts after buffer {} (PTS@arrival after the window start): {}",
        i - first,
        list.join(" ")
    )
}

/// What `largest_gaps` found in a window.
struct Gaps {
    /// Largest gap in arrival time.
    wall: Duration,
    /// How long after the window's start that gap ended; `None` when it is the tail
    /// of the window.
    wall_ended_after: Option<Duration>,
    /// Largest gap in PTS.
    pts: Duration,
    /// Buffers that arrived in the window.
    count: usize,
}

/// The largest gap between buffers in `[from, until]`, in arrival time and in PTS. The
/// time from the last buffer to `until` counts as a gap, so a stage that stopped is
/// caught.
fn largest_gaps(seen: &[Seen], from: Instant, until: Instant) -> Gaps {
    let mut wall = Duration::ZERO;
    let mut wall_ended_after = None;
    let mut pts = Duration::ZERO;
    let mut count = 0;
    for pair in seen.windows(2) {
        let (before, after) = (pair[0], pair[1]);
        if after.0 < from || after.0 > until {
            continue;
        }
        count += 1;
        let gap = after.0 - before.0;
        if gap > wall {
            wall = gap;
            wall_ended_after = Some(after.0.saturating_duration_since(from));
        }
        if let (Some(a), Some(b)) = (before.1, after.1) {
            pts = pts.max(Duration::from_nanos(
                b.nseconds().saturating_sub(a.nseconds()),
            ));
        }
    }
    if let Some(last) = seen.last() {
        let tail = until.saturating_duration_since(last.0.max(from));
        if tail > wall {
            wall = tail;
            wall_ended_after = None;
        }
    }
    Gaps {
        wall,
        wall_ended_after,
        pts,
        count,
    }
}

fn describe(ended: Option<Duration>) -> String {
    match ended {
        Some(at) => format!("ended {at:?} after the window start"),
        None => "not ended by a buffer (tail of the window)".to_string(),
    }
}

/// The flow's latency as a query on the pipeline answers it.
fn flow_latency(pipeline: &gst::Pipeline) -> String {
    let mut query = gst::query::Latency::new();
    if pipeline.query(&mut query) {
        let (live, min, max) = query.result();
        format!("live {live}, min {min:?}, max {max:?}")
    } else {
        "the latency query was not answered".to_string()
    }
}

/// Factory names of the video decoders in the pipeline, `decodebin`'s children
/// included.
fn video_decoders(pipeline: &gst::Pipeline) -> Vec<String> {
    pipeline
        .iterate_recurse()
        .into_iter()
        .flatten()
        .filter_map(|element| element.factory())
        .filter(|factory| {
            factory
                .metadata(gst::ELEMENT_METADATA_KLASS)
                .is_some_and(|klass| klass.contains("Decoder") && klass.contains("Video"))
        })
        .map(|factory| factory.name().to_string())
        .collect()
}

/// PTS of every video sample in the recording `path`.
fn video_samples(path: &std::path::Path) -> Vec<gst::ClockTime> {
    let pipeline = gst::parse::launch("filesrc name=src ! qtdemux name=d")
        .expect("demux pipeline")
        .downcast::<gst::Pipeline>()
        .unwrap();
    // `location` as a property, not in the launch string (Windows paths, #1434).
    pipeline
        .by_name("src")
        .unwrap()
        .set_property("location", path.to_str().unwrap());
    let samples: Arc<Mutex<Vec<gst::ClockTime>>> = Arc::default();
    let demux = pipeline.by_name("d").unwrap();
    let pipeline_weak = pipeline.downgrade();
    let samples_for_pads = Arc::clone(&samples);
    demux.connect_pad_added(move |_demux, pad| {
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add(&sink).unwrap();
        sink.sync_state_with_parent().unwrap();
        pad.link(&sink.static_pad("sink").unwrap()).unwrap();
        let samples = Arc::clone(&samples_for_pads);
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            // Some demuxers set caps after pad-added, so read them here.
            let video = pad
                .current_caps()
                .and_then(|c| c.structure(0).map(|s| s.name().starts_with("video/")))
                .unwrap_or(false);
            if let (true, Some(gst::PadProbeData::Buffer(b))) = (video, info.data.as_ref()) {
                if let Some(pts) = b.pts() {
                    samples.lock().unwrap().push(pts);
                }
            }
            gst::PadProbeReturn::Ok
        });
    });
    pipeline.set_state(gst::State::Playing).unwrap();
    let bus = pipeline.bus().unwrap();
    let msg = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(20),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Error(err)) => {
            panic!("{} does not demux: {}", path.display(), err.error())
        }
        Some(_) => {}
        None => panic!("demuxing {} did not reach EOS in 20 s", path.display()),
    }
    pipeline.set_state(gst::State::Null).unwrap();
    let mut result = samples.lock().unwrap().clone();
    result.sort();
    result
}

/// The SRT caller: test video through x264 with B-frame settings, AAC, MPEG-TS. The
/// counter has the number of B-frames (PTS below one before it in decode order) and
/// the buffers seen at the encoder's src.
struct Sender {
    pipeline: gst::Pipeline,
    b_frames: Arc<AtomicUsize>,
    frames: Arc<AtomicUsize>,
}

fn build_sender(port: u16, preset: &str, bframes: u32) -> Sender {
    let pipeline = gst::parse::launch(&format!(
        "mpegtsmux name=mux ! srtsink name=caller uri=srt://127.0.0.1:{port}?mode=caller \
         latency=500 sync=false \
         videotestsrc is-live=true pattern=ball ! \
         video/x-raw,format=I420,width=1280,height=720,framerate={FPS}/1 ! \
         x264enc name=venc speed-preset={preset} bframes={bframes} b-adapt=false rc-lookahead=5 \
         key-int-max=30 ! video/x-h264,stream-format=byte-stream,alignment=au ! h264parse ! \
         queue ! mux. \
         audiotestsrc is-live=true ! audio/x-raw,rate=48000,channels=2 ! avenc_aac ! \
         aacparse ! queue ! mux."
    ))
    .expect("sender pipeline")
    .downcast::<gst::Pipeline>()
    .unwrap();
    let b_frames = Arc::new(AtomicUsize::new(0));
    let frames = Arc::new(AtomicUsize::new(0));
    let highest = Arc::new(Mutex::new(0u64));
    let (b, f, h) = (
        Arc::clone(&b_frames),
        Arc::clone(&frames),
        Arc::clone(&highest),
    );
    pad_of(&pipeline, "venc", "src").add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
        if let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data {
            if let Some(pts) = buffer.pts() {
                let mut highest = h.lock().unwrap();
                if pts.nseconds() < *highest {
                    b.fetch_add(1, Ordering::Relaxed);
                } else {
                    *highest = pts.nseconds();
                }
            }
            f.fetch_add(1, Ordering::Relaxed);
        }
        gst::PadProbeReturn::Ok
    });
    Sender {
        pipeline,
        b_frames,
        frames,
    }
}

/// Stops the flow and the main loop when the run ends, also on a failed assertion.
struct Started {
    manager: strom::gst::pipeline::PipelineManager,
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

/// Run `body` on its own thread and fail, naming the call in progress, if it has not
/// ended within `limit`. `phase` is what the body last said it was doing. A stalled
/// call otherwise holds the serial locks until the whole binary is killed (#1339).
fn with_deadline<T: Send + 'static>(
    limit: Duration,
    phase: &Arc<Mutex<String>>,
    body: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("bframe-join-srt-run".into())
        .spawn(move || {
            let _ = tx.send(body());
        })
        .expect("spawn the run thread");
    match rx.recv_timeout(limit) {
        Ok(value) => value,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!(
            "the run did not end within {limit:?}; it was in: {}",
            phase.lock().unwrap()
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => match handle.join() {
            Err(panic) => std::panic::resume_unwind(panic),
            Ok(()) => panic!("the run thread ended without a result"),
        },
    }
}

fn set_phase(phase: &Arc<Mutex<String>>, what: &str) {
    *phase.lock().unwrap() = what.to_string();
}

/// One stage of the program path, with what its probe recorded.
struct Stage {
    name: &'static str,
    log: Log,
}

/// One run of the beta flow.
#[derive(Clone, Copy)]
struct Case {
    tag: &'static str,
    /// The x264 speed preset of the sender.
    preset: &'static str,
    /// The sender's x264 `bframes`.
    bframes: u32,
    /// Asserts that the sender made B-frames; otherwise the line
    /// `BFRAME_BETA .. B-frames in the source` says.
    expect_b_frames: bool,
    /// The vision mixer block's `min_upstream_latency` in ms; `None` is the block default.
    min_upstream_latency: Option<u64>,
    /// Asserts that the program, the recorder's input and the recording have no gap. A
    /// case at the block defaults does not: the maintainers accepted the hole at the
    /// defaults (#1525, decision B), so it reports the gaps and asserts only that every
    /// stage gets a buffer after the join.
    assert_no_gap: bool,
}

fn run(case: Case) {
    // All four cases still run on the Linux CI job. The Windows runner has no usable
    // GL, so there they return at `ready` below.
    if common::skip_known_ci_failure(
        &["macos"],
        "the Live Recorder writes no file on the macOS runner (isofmp4mux with FFmpeg 9.1 AAC), \
         #1334, #1636",
    ) {
        return;
    }
    gst::init().unwrap();
    common::init_static_plugins();
    common::require_elements(REQUIRED);
    if !ready(Backend::Gpu) {
        return;
    }
    let phase = Arc::new(Mutex::new("start".to_string()));
    let phase_for_run = Arc::clone(&phase);
    // `PipelineManager::new` calls `block_in_place` and `Handle::current().block_on`, so
    // the run thread needs a multi-thread Tokio runtime in context. The runtime is
    // kept here; the run thread enters its handle.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let handle = runtime.handle().clone();
    let failures = with_deadline(RUN_DEADLINE, &phase, move || {
        let _runtime_context = handle.enter();
        run_flow(case, &phase_for_run)
    });
    assert!(
        failures.is_empty(),
        "program stopped at the join in the beta setup of #1525 ({}, x264 {}):\n{}",
        case.tag,
        case.preset,
        failures.join("\n")
    );
}

/// The run itself. Returns what failed, after every measurement is reported.
fn run_flow(case: Case, phase: &Arc<Mutex<String>>) -> Vec<String> {
    let Case {
        tag,
        preset,
        bframes,
        expect_b_frames,
        min_upstream_latency,
        assert_no_gap,
    } = case;
    strom::gpu::detect_gpu_capabilities();
    let port0 = srt_port(None);
    let port1 = srt_port(Some(port0));
    let media = tempfile::tempdir().expect("temp media dir");

    // The mixer's geometry refresh and the bus watch need a main loop. The real app
    // has one; a test does not.
    let main_loop = gst::glib::MainLoop::new(None, false);
    let thread = {
        let ml = main_loop.clone();
        std::thread::spawn(move || ml.run())
    };
    set_phase(phase, "building the flow with the real blocks");
    let flow = beta_flow(tag, port0, port1, min_upstream_latency);
    let manager = common::manager::build_with(
        &flow,
        strom::events::EventBroadcaster::with_capacity(4096),
        media.path().to_path_buf(),
    )
    .expect("build the beta flow");
    let mut started = Started {
        manager,
        main_loop,
        thread: Some(thread),
    };
    let pipeline = started.manager.pipeline().clone();

    // Probes: the four points of the program path.
    let mut stages: Vec<Stage> = [
        ("input0_decoded", "in0:video_output", "src"),
        ("mixer_src", "vm:mixer", "src"),
        ("videoenc_src", "enc:capsfilter", "src"),
        ("recorder_video_in", "rec:video_input_0", "sink"),
    ]
    .into_iter()
    .map(|(name, element, pad)| {
        let log: Log = Arc::default();
        record(&pad_of(&pipeline, element, pad), &log);
        Stage { name, log }
    })
    .collect();
    // Last, so the indices above stay: the joining input's own sink pad on the mixer,
    // to tell a buffer that arrives late at the mixer from one the mixer holds back.
    if let Some(pad) = pad_if_any(&pipeline, "vm:mixer", "sink_0") {
        let log: Log = Arc::default();
        record(&pad, &log);
        stages.push(Stage {
            name: "mixer_sink_0",
            log,
        });
    } else {
        report(&format!(
            "BFRAME_BETA {tag}: vm:mixer has no sink_0 pad to probe"
        ));
    }

    // Every LATENCY message, with the time since the flow started. The flow's own bus
    // handler redistributes it; this only records. The closure holds no GStreamer
    // object.
    let latency_messages: Arc<Mutex<Vec<(Instant, String)>>> = Arc::default();
    let latency_handler = {
        let messages = Arc::clone(&latency_messages);
        pipeline
            .bus()
            .expect("flow bus")
            .connect_message(Some("latency"), move |_bus, message| {
                let from = message
                    .src()
                    .map(|s| s.path_string().to_string())
                    .unwrap_or_default();
                messages.lock().unwrap().push((Instant::now(), from));
            })
    };

    set_phase(phase, "PipelineManager::start");
    started.manager.start().expect("start the beta flow");
    let flow_started = Instant::now();

    set_phase(phase, "waiting for the program to run before the join");
    while flow_started.elapsed() < JOIN_AFTER {
        std::thread::sleep(Duration::from_millis(20));
    }
    let before_buffers = stages[1].log.lock().unwrap().len();
    let latency_before = flow_latency(&pipeline);

    set_phase(phase, "starting the SRT caller pipeline");
    let sender = build_sender(port0, preset, bframes);
    sender
        .pipeline
        .set_state(gst::State::Playing)
        .expect("the SRT caller accepts PLAYING");
    let joined_at = Instant::now();
    let (sender_state, sender_current, _) = sender.pipeline.state(gst::ClockTime::from_seconds(10));
    report(&format!(
        "BFRAME_BETA {tag}: caller pipeline {sender_state:?}, {sender_current:?}, {:?} after \
         the join call",
        joined_at.elapsed()
    ));

    set_phase(phase, "watching the stages after the join");
    let mut latency_after_1s = String::new();
    let mut taken_after_1s = false;
    let watch_until = joined_at + WATCH;
    // Every change of the flow's and the mixer's latency answer, polled every 50 ms, with
    // the time after the join: names the moment latency grows against the moment the
    // program stalls.
    let mut latency_changes: Vec<(Duration, String, String)> = vec![(
        Duration::ZERO,
        flow_latency(&pipeline),
        mixer_latency(&pipeline),
    )];
    // The joining input's chain, element by element, printed whenever any line changes.
    let mut chain_last: Vec<String> = Vec::new();
    let mut next_poll = Instant::now();
    while Instant::now() < watch_until + Duration::from_millis(50) {
        std::thread::sleep(Duration::from_millis(20));
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + Duration::from_millis(50);
            let (flow_now, mixer_now) = (flow_latency(&pipeline), mixer_latency(&pipeline));
            if latency_changes
                .last()
                .is_none_or(|(_, f, m)| *f != flow_now || *m != mixer_now)
            {
                latency_changes.push((joined_at.elapsed(), flow_now, mixer_now));
            }
            let chain_now = chain_latency(&pipeline);
            if chain_now != chain_last {
                for line in &chain_now {
                    report(&format!(
                        "BFRAME_BETA latency {line} ({tag}, {:?} after the join)",
                        joined_at.elapsed()
                    ));
                }
                chain_last = chain_now;
            }
        }
        if !taken_after_1s && joined_at.elapsed() >= Duration::from_secs(1) {
            latency_after_1s = flow_latency(&pipeline);
            taken_after_1s = true;
        }
    }
    let latency_after = flow_latency(&pipeline);
    let decoders = video_decoders(&pipeline);
    let b_frames = sender.b_frames.load(Ordering::Relaxed);
    let sent_frames = sender.frames.load(Ordering::Relaxed);

    set_phase(phase, "stopping the SRT caller pipeline");
    let _ = sender.pipeline.set_state(gst::State::Null);
    pipeline
        .bus()
        .expect("flow bus")
        .disconnect(latency_handler);
    set_phase(
        phase,
        "PipelineManager::stop (the recorder finishes its file)",
    );
    started
        .manager
        .stop()
        .expect("stop the beta flow; the recorder drains its file");

    // Report.
    report(&format!(
        "BFRAME_BETA {tag}: x264 speed-preset {preset}, bframes={bframes}: {b_frames} B-frames in \
         {sent_frames} frames at the sender's encoder (B-frames present: {}); vision mixer \
         min_upstream_latency {}",
        b_frames > 0,
        min_upstream_latency.map_or("default".to_string(), |ms| format!("{ms} ms"))
    ));
    report(&format!(
        "BFRAME_BETA {tag}: decoder factories in the flow: {decoders:?}"
    ));
    report(&format!(
        "BFRAME_BETA {tag}: flow latency before the join: {latency_before}; 1 s after: \
         {latency_after_1s}; at the end of the watch: {latency_after}"
    ));
    {
        let messages = latency_messages.lock().unwrap();
        report(&format!(
            "BFRAME_BETA {tag}: {} LATENCY messages in the run",
            messages.len()
        ));
        for (at, from) in messages.iter() {
            let relative = if *at >= joined_at {
                format!("{:?} after the join", *at - joined_at)
            } else {
                format!("{:?} before the join", joined_at - *at)
            };
            report(&format!(
                "BFRAME_BETA {tag}: LATENCY from {from}, {relative}"
            ));
        }
    }
    for (at, flow_answer, mixer_answer) in &latency_changes {
        report(&format!(
            "BFRAME_BETA {tag}: latency seen {at:?} after the join: flow [{flow_answer}]; \
             mixer [{mixer_answer}]"
        ));
    }
    report(&format!(
        "BFRAME_BETA {tag}: {before_buffers} program buffers at the mixer src before the join"
    ));

    let limit = FRAME_INTERVAL + TOLERANCE;
    let arrival_limit = FRAME_INTERVAL + ARRIVAL_TOLERANCE;
    let mut failures = Vec::new();
    if expect_b_frames && b_frames == 0 {
        failures.push(format!(
            "the sender's x264 {preset} made no B-frames (PTS never step back in decode order), \
             so the run does not exercise the case"
        ));
    }
    if before_buffers < WARMUP_BUFFERS {
        failures.push(format!(
            "only {before_buffers} program buffers in {JOIN_AFTER:?} before the join"
        ));
    }
    let mut recorder_arrival_gap = Duration::ZERO;
    for stage in &stages {
        let seen = stage.log.lock().unwrap().clone();
        // The decoded video of input 0 only starts at the join; the others run before
        // it, so a stall at the join shows as a gap in them.
        let from = if stage.name == "input0_decoded" || stage.name == "mixer_sink_0" {
            seen.iter()
                .map(|s| s.0)
                .find(|t| *t >= joined_at)
                .unwrap_or(joined_at)
        } else {
            joined_at
        };
        let first_after = seen
            .iter()
            .map(|s| s.0)
            .find(|t| *t >= joined_at)
            .map(|t| t - joined_at);
        let gaps = largest_gaps(&seen, from, watch_until);
        report(&format!(
            "BFRAME_BETA {tag}: stage {}: {} buffers in the watch; first buffer {first_after:?} \
             after the join; largest arrival gap {:?} ({}); largest PTS gap {:?}",
            stage.name,
            gaps.count,
            gaps.wall,
            describe(gaps.wall_ended_after),
            gaps.pts
        ));
        if let Some(ended) = gaps.wall_ended_after {
            // Windows of the stages that start at the join start at the join; the two that
            // start at their first buffer are relative to that buffer.
            report(&format!(
                "BFRAME_BETA {tag}: stage {}: the largest gap began {:?} after the window start",
                stage.name,
                ended.saturating_sub(gaps.wall)
            ));
        }
        if stage.name == "mixer_src" || stage.name == "mixer_sink_0" {
            report(&format!(
                "BFRAME_BETA {tag}: stage {}: {}",
                stage.name,
                around_largest_gap(&seen, joined_at, watch_until)
            ));
        }
        if stage.name == "recorder_video_in" {
            recorder_arrival_gap = gaps.wall;
        }
        if gaps.count == 0 {
            failures.push(format!("stage {}: no buffer after the join", stage.name));
        }
        // Criterion, in a case with `assert_no_gap`: the mixer src has no gap over one
        // frame plus the tolerance. The other stages are reported, to name where a gap
        // first shows.
        if assert_no_gap && stage.name == "mixer_src" {
            if gaps.wall > arrival_limit {
                failures.push(format!(
                    "mixer src: largest arrival gap {:?} over {arrival_limit:?}",
                    gaps.wall
                ));
            }
            if gaps.pts > limit {
                failures.push(format!(
                    "mixer src: largest PTS gap {:?} over {limit:?}",
                    gaps.pts
                ));
            }
        }
    }
    if assert_no_gap && recorder_arrival_gap >= RECORDER_QUIET {
        failures.push(format!(
            "recorder video input: gap of {recorder_arrival_gap:?} reaches the keep-alive's \
             {RECORDER_QUIET:?}, where the Live Recorder logs \"video 0 has been quiet\""
        ));
    }

    // The recorded file (criterion 1).
    let files = recorder::recordings(media.path(), "beta");
    report(&format!(
        "BFRAME_BETA {tag}: recorded files: {}",
        files.len()
    ));
    if files.is_empty() {
        failures.push("the Live Recorder wrote no file".to_string());
    }
    let recorder_first = stages[3].log.lock().unwrap().first().map(|s| s.0);
    for file in &files {
        set_phase(phase, "demuxing the recording");
        let samples = video_samples(file);
        let Some(first) = samples.first().copied() else {
            failures.push("the recording has no video sample".to_string());
            continue;
        };
        let (mut gap, mut gap_at) = (gst::ClockTime::ZERO, gst::ClockTime::ZERO);
        for pair in samples.windows(2) {
            if pair[0].saturating_sub(first)
                < gst::ClockTime::from_nseconds(FILE_WARMUP.as_nanos() as u64)
            {
                continue;
            }
            let d = pair[1].saturating_sub(pair[0]);
            if d > gap {
                gap = d;
                gap_at = pair[1].saturating_sub(first);
            }
        }
        let join_in_file = recorder_first.map(|t| joined_at.saturating_duration_since(t));
        report(&format!(
            "BFRAME_BETA {tag}: recording: {} video samples; largest video sample gap {gap:?}, \
             ending {gap_at:?} into the file; the join was about {join_in_file:?} into it \
             (first video buffer at the recorder's input)",
            samples.len()
        ));
        let file_limit = FRAME_INTERVAL + TOLERANCE;
        if assert_no_gap && Duration::from_nanos(gap.nseconds()) > file_limit {
            failures.push(format!(
                "recording: video sample gap {gap:?} ending {gap_at:?} into the file, over \
                 {file_limit:?}"
            ));
        }
    }
    drop(started);
    failures
}

// The two cases at the block defaults report the hole and do not assert it away: the
// maintainers accepted it (#1525, decision B). They still assert that every stage gets
// a buffer after the join.
#[test]
#[serial_test::serial(srt)]
#[serial_test::serial(gl)]
fn program_keeps_going_when_a_bframe_srt_source_joins_in_the_beta_setup() {
    run(Case {
        tag: "bframes",
        preset: "superfast",
        bframes: 2,
        expect_b_frames: true,
        min_upstream_latency: None,
        assert_no_gap: false,
    });
}

#[test]
#[serial_test::serial(srt)]
#[serial_test::serial(gl)]
fn program_keeps_going_when_the_betas_ultrafast_srt_source_joins_in_the_beta_setup() {
    run(Case {
        tag: "ultrafast",
        preset: "ultrafast",
        bframes: 2,
        expect_b_frames: false,
        min_upstream_latency: None,
        assert_no_gap: false,
    });
}

/// Case 1 of #1525: a sender without B-frames at the mixer defaults. Report only: it
/// settles whether the hole at the join comes from the SRT latency or from B-frames.
#[test]
#[serial_test::serial(srt)]
#[serial_test::serial(gl)]
fn program_gap_at_the_join_without_bframes_is_reported() {
    run(Case {
        tag: "bframes0",
        preset: "superfast",
        bframes: 0,
        expect_b_frames: false,
        min_upstream_latency: None,
        assert_no_gap: false,
    });
}

/// Case 2 of #1525: the B-frame sender with the vision mixer's `min_upstream_latency`
/// at 700 ms, a value to try (the chain latency seen on the join was 533 to 600 ms).
/// Asserts the no-gap limits at the mixer src and in the recording; the flow latency
/// before the join is in the report.
#[test]
#[serial_test::serial(srt)]
#[serial_test::serial(gl)]
fn program_keeps_going_when_a_bframe_srt_source_joins_with_min_upstream_latency_700() {
    run(Case {
        tag: "bframes_min_upstream_700",
        preset: "superfast",
        bframes: 2,
        expect_b_frames: true,
        min_upstream_latency: Some(700),
        assert_no_gap: true,
    });
}
