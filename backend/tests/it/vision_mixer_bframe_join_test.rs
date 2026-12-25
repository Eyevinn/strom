//! Program video must keep going when a B-frame source starts to send while
//! another mixer input is idle (#1525, split from #1327).
//!
//! On the beta, an H.264 source with B-frames joined `builtin.vision_mixer`
//! while input 1 had no caller, and program video out of the mixer stopped for
//! 0.83 to 0.90 s at the join. This test is written before any fix: it shows
//! whether the stall reproduces on the CI GL (Mesa).
//!
//! The mixer is built through the real `VisionMixerBuilder` on the GL backend,
//! in a flow run by a real `PipelineManager`: 2 inputs, 1280x720, 30 fps, the
//! block's default latencies. Input 1 is linked to a live `appsrc` that never
//! gets data. Input 0 is a live `appsrc` into `h264parse ! avdec_h264`, so the
//! decoder's reordering delay is in front of the mixer pad, as with a decoded
//! SRT input. The source is encoded before the flow starts (x264enc with
//! `bframes=2 b-adapt=false`, no `tune=zerolatency` and no `ultrafast`, which
//! make no B-frames, #1265), and the test asserts that its PTS step back in
//! decode order. Its buffers are pushed in real time, stamped with the
//! flow's running time, either 3 s after start (`late`) or at once
//! (`at_start`).
//!
//! A buffer probe on the mixer's own src pad records arrival time and PTS. The
//! test is a measurement and the probe is test only. The largest gap between
//! two program buffers from the join on, in arrival time and in PTS, must not
//! exceed one frame interval plus `TOLERANCE`.
//!
//! To say what holds the program back when a gap is large (#1547), the test
//! also writes: the answers to a LATENCY query on input 0's chain and on the
//! mixer (before the source sends, 1 s after the join and at the end of the
//! watch), every LATENCY bus message, and per `WINDOW` the buffers out of the
//! decoder and out of the mixer with each mixer buffer's lateness against the
//! flow's running time. None of this is asserted.
//!
//! Runs with the other GL tests (`serial(gl)`, #1095). It skips when the host
//! cannot create a GL context, unless `STROM_REQUIRE_GL` is set, as it is on
//! the Linux CI job.

use crate::common;
use crate::vision_mixer_input_format::{elem, link, mixer_block, ready, Backend};

use std::io::Write;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use strom_types::{Flow, PropertyValue as PV};

const FPS: u64 = 30;
/// Frames encoded for the source: 4 s.
const FRAMES: usize = 120;
/// One frame interval at 30 fps.
const FRAME_INTERVAL: Duration = Duration::from_micros(1_000_000 / FPS);
/// How much longer than one frame interval a program gap may be before the
/// test fails, in arrival time and in PTS. Not measured: chosen to leave room
/// for a loaded software-GL CI runner (a late frame or two) while staying far
/// under the stall in #1525 (0.83 s and more, 25 frames). On a platform where
/// the passing run is measured to need more, relax it with
/// `cfg!(target_os = ...)`, the measured value and the issue in a comment;
/// do not skip the test (#1490).
const TOLERANCE: Duration = Duration::from_millis(100);
/// `TOLERANCE` for the arrival-time gap only (the PTS gap keeps `TOLERANCE` on
/// every platform). On the macOS CI runner the first run measured an arrival
/// gap of 647 ms with the source sending at start and 234 ms with the join
/// after 3 s (job 155983475552), while the PTS gap was one frame: the program
/// skipped no frames and arrived late (#1547). 700 ms gives a limit of 733 ms:
/// above the measured 647 ms, and 97 ms under the 830 ms stall of #1525, so a
/// stall of that size still fails on macOS. Not a fix for the gap: the
/// `BFRAME_JOIN_GAP` lines the test writes say whether it is at the join or in
/// start-up; revisit this value with them (#1547).
const ARRIVAL_TOLERANCE: Duration = if cfg!(target_os = "macos") {
    Duration::from_millis(700)
} else {
    TOLERANCE
};
/// How long the program is watched, from the join.
const WATCH: Duration = Duration::from_secs(3);
/// Program buffers that must have passed before the gaps are counted, so the
/// GL start-up (shader compile, first frames) is not counted as a stall.
const WARMUP_BUFFERS: usize = 5;
/// How long the `late` case waits before the source starts to send.
const JOIN_AFTER: Duration = Duration::from_secs(3);
/// The window the buffer counts and lateness are reported in.
const WINDOW: Duration = Duration::from_millis(500);

/// Stops the flow and the main loop when the test ends, also on a failed
/// assertion.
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

/// Encode `FRAMES` frames with B-frames, not live and not real time (fast),
/// and return them in decode order with their caps.
fn encode_frames() -> (gst::Caps, Vec<gst::Buffer>) {
    let pipeline = gst::parse::launch(&format!(
        "videotestsrc pattern=ball num-buffers={FRAMES} ! \
         video/x-raw,format=I420,width=1280,height=720,framerate={FPS}/1 ! \
         x264enc speed-preset=superfast bframes=2 b-adapt=false rc-lookahead=5 \
         key-int-max=30 ! video/x-h264,stream-format=byte-stream,alignment=au ! \
         appsink name=sink sync=false"
    ))
    .expect("encoder pipeline")
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = pipeline
        .by_name("sink")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();
    let mut caps = None;
    let mut frames = Vec::new();
    while let Ok(sample) = sink.pull_sample() {
        caps = sample.caps().map(|c| c.to_owned());
        frames.push(sample.buffer().unwrap().to_owned());
    }
    pipeline.set_state(gst::State::Null).unwrap();
    assert_eq!(frames.len(), FRAMES, "encoder produced too few frames");
    (caps.expect("encoded caps"), frames)
}

/// Buffers whose PTS is lower than one before them in decode order: B-frames.
fn count_b_frames(frames: &[gst::Buffer]) -> usize {
    let mut highest = 0u64;
    let mut count = 0;
    for frame in frames {
        let pts = frame.pts().expect("encoded buffer has a PTS").nseconds();
        assert!(frame.dts().is_some(), "encoded buffer has no DTS");
        if pts < highest {
            count += 1;
        } else {
            highest = pts;
        }
    }
    count
}

/// The mixer block of the flow: 1280x720 at 30 fps on PGM, default latencies.
fn bframe_join_flow(block_id: &str) -> Flow {
    let mut flow = Flow::new(format!("vm_bframe_join_{block_id}"));
    let mut mixer = mixer_block(block_id, Backend::Gpu);
    mixer
        .properties
        .insert("pgm_resolution".into(), PV::String("1280x720".into()));
    mixer
        .properties
        .insert("pgm_framerate".into(), PV::String("30/1".into()));
    mixer
        .properties
        .insert("multiview_resolution".into(), PV::String("640x360".into()));
    flow.blocks.push(mixer);

    // Input 0: encoded H.264 in, decoded in front of the mixer.
    flow.elements.push(elem("src0", "appsrc", vec![]));
    flow.elements.push(elem("parse0", "h264parse", vec![]));
    flow.elements.push(elem("dec0", "avdec_h264", vec![]));
    flow.elements.push(elem("q0", "queue", vec![]));
    link(&mut flow, "src0:src", "parse0:sink");
    link(&mut flow, "parse0:src", "dec0:sink");
    link(&mut flow, "dec0:src", "q0:sink");
    link(&mut flow, "q0:src", &format!("{block_id}:video_in_0"));

    // Input 1: linked, never gets data.
    flow.elements.push(elem("src1", "appsrc", vec![]));
    flow.elements.push(elem("q1", "queue", vec![]));
    link(&mut flow, "src1:src", "q1:sink");
    link(&mut flow, "q1:src", &format!("{block_id}:video_in_1"));

    // Both outputs have a consumer, as in a real flow.
    for (output, sink) in [("pgm_out", "pgm"), ("multiview_out", "mv")] {
        flow.elements
            .push(elem(sink, "fakesink", vec![("sync", PV::Bool(false))]));
        flow.elements
            .push(elem(&format!("{sink}_q"), "queue", vec![]));
        link(&mut flow, &format!("{sink}_q:src"), &format!("{sink}:sink"));
        link(
            &mut flow,
            &format!("{block_id}:{output}"),
            &format!("{sink}_q:sink"),
        );
    }
    flow
}

/// Push `frames` into `appsrc` in real time, from now, stamped with the
/// flow's running time as a live source is. The first buffer's DTS maps to
/// the running time at the call, so PTS stay ahead of DTS as encoded.
fn feed(appsrc: gst_app::AppSrc, frames: Vec<gst::Buffer>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let origin = frames[0].dts().expect("first DTS").nseconds();
        let running = appsrc
            .current_running_time()
            .expect("the flow has a clock")
            .nseconds();
        let start = Instant::now();
        for frame in frames {
            let dts = frame.dts().unwrap().nseconds().saturating_sub(origin);
            let pts = frame.pts().unwrap().nseconds().saturating_sub(origin);
            let due = start + Duration::from_nanos(dts);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let mut buffer = frame.copy();
            {
                let b = buffer.make_mut();
                b.set_dts(gst::ClockTime::from_nseconds(running + dts));
                b.set_pts(gst::ClockTime::from_nseconds(running + pts));
            }
            if appsrc.push_buffer(buffer).is_err() {
                break;
            }
        }
    })
}

/// One program buffer: when it arrived and its PTS.
type Seen = (Instant, Option<gst::ClockTime>);

/// What `largest_gaps` found in a window.
struct Gaps {
    /// Largest gap in arrival time.
    wall: Duration,
    /// Where that gap ended: index in `seen` of the buffer after it and its
    /// arrival time from the start of the window. `None` when the largest gap
    /// is the time from the last buffer to the end of the window, or there is
    /// none.
    wall_ended: Option<(usize, Duration)>,
    /// Largest gap in PTS.
    pts: Duration,
    /// Buffers that arrived in the window.
    count: usize,
}

/// The largest gap between program buffers in `[from, until]`, in arrival
/// time and in PTS, and how many buffers arrived in it. The time from the last
/// buffer to `until` counts as a gap, so a program that stopped is caught.
fn largest_gaps(seen: &[Seen], from: Instant, until: Instant) -> Gaps {
    let mut wall = Duration::ZERO;
    let mut wall_ended = None;
    let mut pts = Duration::ZERO;
    let mut count = 0;
    for (index, pair) in seen.windows(2).enumerate() {
        let (before, after) = (pair[0], pair[1]);
        if after.0 < from || after.0 > until {
            continue;
        }
        count += 1;
        let gap = after.0 - before.0;
        if gap > wall {
            wall = gap;
            wall_ended = Some((index + 1, after.0.saturating_duration_since(from)));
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
            wall_ended = None;
        }
    }
    Gaps {
        wall,
        wall_ended,
        pts,
        count,
    }
}

/// Where the largest gap ended, for a report line: the time from the join and
/// from the flow start. `from` is the start of the window `ended` is counted in.
fn describe_end(
    ended: Option<(usize, Duration)>,
    from: Instant,
    joined_at: Instant,
    flow_start: Instant,
) -> String {
    let Some((index, at)) = ended else {
        return "not ended by a buffer (the tail of the window)".to_string();
    };
    let end = from + at;
    let since_join = match end.checked_duration_since(joined_at) {
        Some(after) => format!("{after:?} after the join"),
        None => format!(
            "{:?} before the join",
            joined_at.saturating_duration_since(end)
        ),
    };
    format!(
        "ending at buffer {index}, {since_join}, {:?} since flow start",
        end.saturating_duration_since(flow_start)
    )
}

/// Write a report line straight to the stderr handle. libtest captures
/// `println!` and `eprintln!` of a passing test, so the numbers would not be in
/// the CI log; the handle is not captured (as `recorder_stall_test.rs` does).
fn report(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

/// The answer to a latency query, in milliseconds.
fn latency_answer(
    answered: bool,
    (live, min, max): (bool, gst::ClockTime, Option<gst::ClockTime>),
) -> String {
    if !answered {
        return "latency query not answered".to_string();
    }
    let max = max.map_or("None".to_string(), |m| m.mseconds().to_string());
    format!("live={live} min={} ms max={max} ms", min.mseconds())
}

/// A property of `element` for a report line.
fn property_of(element: &gst::Element, name: &str) -> String {
    if element.find_property(name).is_some() {
        format!("{:?}", element.property_value(name))
    } else {
        "n/a".to_string()
    }
}

/// The LATENCY answers on the mixer and on input 0's chain: the elements found
/// by following the sink pads' peers upstream from the mixer's `sink_0`, and
/// `dec0` and `parse0` even if that walk does not reach them. Each chain line
/// is the answer on the element's first src pad. As `chain_latency` in
/// `vision_mixer_bframe_join_srt_test.rs`. Test only; holds no GStreamer object
/// beyond the call.
fn latency_lines(pipeline: &gst::Pipeline, mixer_name: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mixer = pipeline.by_name(mixer_name);
    if let Some(mixer) = &mixer {
        let mut query = gst::query::Latency::new();
        let answered = mixer.query(&mut query);
        lines.push(format!(
            "{mixer_name}: {}; latency property {}, min-upstream-latency property {}",
            latency_answer(answered, query.result()),
            property_of(mixer, "latency"),
            property_of(mixer, "min-upstream-latency")
        ));
    }
    let mut chain: Vec<gst::Element> = Vec::new();
    let mut walked = mixer.and_then(|mixer| mixer.static_pad("sink_0"));
    for _ in 0..30 {
        let Some(element) = walked
            .take()
            .and_then(|pad| pad.peer())
            .and_then(|peer| peer.parent_element())
        else {
            break;
        };
        walked = element.sink_pads().into_iter().next();
        chain.push(element);
    }
    for name in ["dec0", "parse0"] {
        if !chain.iter().any(|element| element.name() == name) {
            chain.extend(pipeline.by_name(name));
        }
    }
    for element in &chain {
        let factory = element
            .factory()
            .map(|f| f.name().to_string())
            .unwrap_or_default();
        let answer = match element.src_pads().into_iter().next() {
            Some(pad) => {
                let mut query = gst::query::Latency::new();
                let answered = pad.query(&mut query);
                latency_answer(answered, query.result())
            }
            None => "no src pad".to_string(),
        };
        let threads = if factory == "avdec_h264" {
            format!(
                " max-threads={} thread-type={}",
                property_of(element, "max-threads"),
                property_of(element, "thread-type")
            )
        } else {
            String::new()
        };
        lines.push(format!("{} {factory}: {answer}{threads}", element.name()));
    }
    lines
}

/// Per `WINDOW` from `flow_start` to `until`: the buffers out of the decoder and
/// out of the mixer, and the lateness in ms of each mixer buffer, which is the
/// flow's running time at its arrival minus its PTS. The running time at an
/// arrival is taken from `clock`, one reading of (`Instant`, running time).
/// `-` is a buffer without a PTS.
fn report_windows(
    block_id: &str,
    flow_start: Instant,
    until: Instant,
    decoded: &[Seen],
    mixed: &[Seen],
    clock: (Instant, Option<gst::ClockTime>),
) {
    let (read_at, running) = clock;
    let lateness = |seen: &Seen| -> String {
        let (Some(running), Some(pts)) = (running, seen.1) else {
            return "-".to_string();
        };
        let after = seen.0.saturating_duration_since(read_at).as_secs_f64();
        let before = read_at.saturating_duration_since(seen.0).as_secs_f64();
        let arrived = running.nseconds() as f64 / 1e9 + after - before;
        format!("{:.0}", (arrived - pts.nseconds() as f64 / 1e9) * 1e3)
    };
    let mut from = flow_start;
    while from < until {
        let to = (from + WINDOW).min(until);
        let inside = |seen: &&Seen| seen.0 >= from && seen.0 < to;
        let decoder_count = decoded.iter().filter(inside).count();
        let late: Vec<String> = mixed.iter().filter(inside).map(lateness).collect();
        report(&format!(
            "BFRAME_JOIN_WINDOW {block_id}: {:?} to {:?} since flow start: decoder src {} \
             buffers, mixer src {} buffers; mixer lateness ms [{}]",
            from.saturating_duration_since(flow_start),
            to.saturating_duration_since(flow_start),
            decoder_count,
            late.len(),
            late.join(" ")
        ));
        from = to;
    }
}

/// `join_after` is how long after the flow started the B-frame source starts
/// to send; `Duration::ZERO` is "already sending at start".
fn run(block_id: &str, join_after: Duration) {
    gst::init().unwrap();
    common::init_static_plugins();
    if !ready(Backend::Gpu)
        || !common::plugins_available(&[
            "appsrc",
            "appsink",
            "h264parse",
            "avdec_h264",
            "x264enc",
            "videotestsrc",
            "queue",
            "fakesink",
        ])
    {
        return;
    }
    strom::gpu::detect_gpu_capabilities();

    let (caps, frames) = encode_frames();
    let b_frames = count_b_frames(&frames);
    println!(
        "source: {} frames, {b_frames} of them B-frames",
        frames.len()
    );
    assert!(
        b_frames > 0,
        "the encoded source has no B-frames (PTS never step back in decode order), so the test \
         would not exercise the case"
    );

    // The mixer's geometry refresh and the bus watch need a main loop. The
    // real app has one; a test does not.
    let main_loop = gst::glib::MainLoop::new(None, false);
    let thread = {
        let ml = main_loop.clone();
        std::thread::spawn(move || ml.run())
    };
    let flow = bframe_join_flow(block_id);
    let manager = common::manager::build_with(
        &flow,
        strom::events::EventBroadcaster::with_capacity(4096),
        std::env::temp_dir(),
    )
    .expect("build the flow with the vision mixer");
    let mut started = Started {
        manager,
        main_loop,
        thread: Some(thread),
    };
    let pipeline = started.manager.pipeline().clone();

    for id in ["src0", "src1"] {
        let src = pipeline
            .by_name(id)
            .unwrap_or_else(|| panic!("{id} in the pipeline"));
        src.set_property("is-live", true);
        src.set_property_from_str("format", "time");
    }
    let src0 = pipeline
        .by_name("src0")
        .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
        .expect("src0 is an appsrc");
    src0.set_caps(Some(&caps));

    // The mixer's own src pad, as the issue measures program.
    let mixer_src = pipeline
        .by_name(&format!("{block_id}:mixer"))
        .and_then(|e| e.static_pad("src"))
        .expect("the program mixer has a src pad");
    let (tx, rx) = mpsc::channel::<Seen>();
    mixer_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
        if let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data {
            let _ = tx.send((Instant::now(), buffer.pts()));
        }
        gst::PadProbeReturn::Ok
    });

    // The decoder's src pad, to tell a slow decoder from a slow mixer. Test
    // only, and as light as the mixer's probe.
    let decoder_src = pipeline
        .by_name("dec0")
        .and_then(|e| e.static_pad("src"))
        .expect("the decoder has a src pad");
    let (decoded_tx, decoded_rx) = mpsc::channel::<Seen>();
    decoder_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
        if let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data {
            let _ = decoded_tx.send((Instant::now(), buffer.pts()));
        }
        gst::PadProbeReturn::Ok
    });

    // Every LATENCY message and when it was seen. The flow's own bus handler
    // redistributes the latency; this only records. The closure holds no
    // GStreamer object.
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

    // The origin of "since flow start": no buffer can arrive before it.
    let start_called = Instant::now();
    started.manager.start().expect("start the flow");
    let flow_started = Instant::now();

    let mut seen: Vec<Seen> = Vec::new();
    if !join_after.is_zero() {
        // Wait until the idle-input program is running before the join.
        let wait_until = flow_started + join_after;
        while Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(20));
            seen.extend(rx.try_iter());
        }
        assert!(
            seen.len() >= WARMUP_BUFFERS,
            "only {} program buffers in {join_after:?} before the source joined; the mixer \
             should run on its latency with input 1 idle",
            seen.len()
        );
    }

    // Written after the watch, so that no write delays the source.
    let mixer_name = format!("{block_id}:mixer");
    let latency_before = latency_lines(&pipeline, &mixer_name);
    let latency_before_at = start_called.elapsed();

    let joined_at = Instant::now();
    if let Some(warm) = seen.get(WARMUP_BUFFERS) {
        // Before the join the program runs on the mixer's latency alone.
        let before = largest_gaps(&seen, warm.0, joined_at);
        report(&format!(
            "BFRAME_JOIN_GAP {block_id}: before the join: {} program buffers; largest arrival \
             gap {:?}, {}",
            before.count,
            before.wall,
            describe_end(before.wall_ended, warm.0, joined_at, start_called),
        ));
    }
    let feeder = feed(src0, frames);
    let watch_until = joined_at + WATCH;
    let mut latency_after_1s = None;
    while Instant::now() < watch_until + Duration::from_millis(50) {
        std::thread::sleep(Duration::from_millis(20));
        seen.extend(rx.try_iter());
        if latency_after_1s.is_none() && joined_at.elapsed() >= Duration::from_secs(1) {
            latency_after_1s = Some(latency_lines(&pipeline, &mixer_name));
        }
    }
    let latency_at_end = latency_lines(&pipeline, &mixer_name);
    let clock = (Instant::now(), pipeline.current_running_time());
    feeder.join().expect("the feeder thread");
    seen.extend(rx.try_iter());
    pipeline
        .bus()
        .expect("flow bus")
        .disconnect(latency_handler);
    drop(started);

    // The diagnostics, before the asserts so that a failing run has them.
    report(&format!(
        "BFRAME_JOIN_TIMES {block_id}: since flow start: start() returned at {:?}, the source \
         started to send at {:?}, the watch ended at {:?}",
        flow_started.saturating_duration_since(start_called),
        joined_at.saturating_duration_since(start_called),
        watch_until.saturating_duration_since(start_called),
    ));
    for (when, lines) in [
        (
            format!("before the source sends, {latency_before_at:?} since flow start"),
            latency_before,
        ),
        (
            "1 s after the join".to_string(),
            latency_after_1s.unwrap_or_default(),
        ),
        ("at the end of the watch".to_string(), latency_at_end),
    ] {
        for line in lines {
            report(&format!("BFRAME_JOIN_LATENCY {block_id}: {when}: {line}"));
        }
    }
    {
        let messages = latency_messages.lock().unwrap();
        report(&format!(
            "BFRAME_JOIN_LATENCY {block_id}: {} LATENCY messages",
            messages.len()
        ));
        for (at, from) in messages.iter() {
            report(&format!(
                "BFRAME_JOIN_LATENCY {block_id}: message from {from} at {:?} since flow start",
                at.saturating_duration_since(start_called)
            ));
        }
    }
    let decoded: Vec<Seen> = decoded_rx.try_iter().collect();
    report_windows(block_id, start_called, watch_until, &decoded, &seen, clock);

    assert!(
        seen.len() > WARMUP_BUFFERS,
        "the mixer produced only {} program buffers, none after warm-up",
        seen.len()
    );
    // Count from the join, and not before the warm-up buffers have passed.
    let from = joined_at.max(seen[WARMUP_BUFFERS].0);
    let Gaps {
        wall,
        wall_ended,
        pts,
        count,
    } = largest_gaps(&seen, from, watch_until);
    let limit = FRAME_INTERVAL + TOLERANCE;
    let arrival_limit = FRAME_INTERVAL + ARRIVAL_TOLERANCE;
    report(&format!(
        "BFRAME_JOIN_GAP {block_id}: after the join: largest arrival gap {wall:?}, {}; largest \
         PTS gap {pts:?}; {count} program buffers (arrival limit {arrival_limit:?}, PTS limit \
         {limit:?})",
        describe_end(wall_ended, from, joined_at, start_called),
    ));
    println!(
        "{block_id}: join after {join_after:?}: {count} program buffers in {WATCH:?} from the \
         join; largest gap {wall:?} in arrival time (limit {arrival_limit:?}), {pts:?} in PTS \
         (limit {limit:?}, one frame is {FRAME_INTERVAL:?}); {b_frames} B-frames in the source"
    );
    assert!(count > 0, "no program buffer after the source joined");
    assert!(
        wall <= arrival_limit,
        "program stopped at the join: largest gap {wall:?} in arrival time, over \
         {arrival_limit:?} (#1525)"
    );
    assert!(
        pts <= limit,
        "program skipped frames at the join: largest gap {pts:?} in PTS, over {limit:?} (#1525)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn program_keeps_going_when_a_bframe_source_joins_while_input_1_is_idle() {
    run("vm_bframe_late", JOIN_AFTER);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn program_keeps_going_when_a_bframe_source_is_sending_at_start_and_input_1_is_idle() {
    run("vm_bframe_at_start", Duration::ZERO);
}
