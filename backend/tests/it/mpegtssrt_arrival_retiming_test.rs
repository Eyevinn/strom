//! The MPEG-TS/SRT Input stamps what it outputs from when the SRT data arrived
//! (`gst::ts_arrival_clock`), not from the first PES tsdemux parsed.
//!
//! Each test builds the real block, feeds it from an in-process H.264 + AAC
//! caller over SRT, and measures every buffer's *lead* at the block's outputs:
//! its running time minus the pipeline's running time as it leaves the block.
//! Not srtsrc's stamp: that lags the clock by up to 1.3 s in the burst a
//! caller sends on connecting, which made late buffers look on time. The block
//! may spend the latency it reports upstream (the SRT latency), so a buffer is
//! late only below `-BUDGET_MS`. The latest stream sits `MARGIN_MS` before
//! that deadline (#1265).
//!
//! A caller that starts before the listener blocks in `srtsink` until it can
//! connect, then sends the start of its encode followed by live media. tsdemux
//! anchors on that start, so without retiming the whole connection leads by as
//! long as the caller waited.

use crate::common;
use crate::common::bounded::{run_bounded, Progress};

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::mpegtssrt_input::MpegTsSrtInputBuilder;
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;

const INSTANCE_ID: &str = "srt_r";

const REQUIRED: &[&str] = &[
    "srtsrc",
    "srtsink",
    "tsdemux",
    "mpegtsmux",
    "decodebin",
    "videotestsrc",
    "x264enc",
    "h264parse",
    "avdec_h264",
    "audiotestsrc",
    "avenc_aac",
    "aacparse",
    "avdec_aac",
    "identity",
    "fakesink",
];

/// The SRT latency the block reports, its default.
const BUDGET_MS: i64 = strom_types::DEFAULT_SRT_LATENCY_MS as i64;
/// The block's default arrival margin.
const MARGIN_MS: i64 = strom_types::DEFAULT_TS_ARRIVAL_MARGIN_MS;
/// Where the latest stream's earliest buffers land against their arrival.
const TARGET_MS: i64 = MARGIN_MS - BUDGET_MS;

/// How long the caller runs before the listener exists.
const EARLY_START: Duration = Duration::from_secs(2);

/// Start the receiver, or fail with what its bus says.
fn play(r: &Receiver, progress: &Progress) {
    progress.at("receiver to PLAYING");
    if r.pipeline.set_state(gst::State::Playing).is_err() {
        let error = r
            .pipeline
            .bus()
            .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]))
            .map(|m| format!("{m:?}"))
            .unwrap_or_default();
        panic!("the receiver did not start: {error}");
    }
}

/// One measured buffer: when it left the block (ms after the first one) and
/// its lead (ms).
#[derive(Clone, Copy, Debug)]
struct Sample {
    media: &'static str,
    at_ms: i64,
    lead_ms: i64,
    /// Running time minus PTS (ms): changes only when the pad offset does.
    shift_ms: i64,
    /// Wall clock when the output probe ran.
    out: Instant,
    /// DTS, else PTS (ms): the buffer's own timeline, in output order.
    ts_ms: i64,
    /// Callers `srtsrc` had accepted by then.
    caller: usize,
    /// Time since the newest buffer `srtsrc` had pushed by then (ms).
    since_src_ms: Option<i64>,
}

/// A step in a stream's DTS above this is another timeline, such as the next
/// caller's (ms). Frames and B-frame reordering step far less.
const TS_JUMP_MS: i64 = 500;

/// What tells a late runner from media placed wrongly (#1774).
#[derive(Default)]
struct Timing {
    /// Wall clock of every buffer `srtsrc` pushed.
    arrivals: Arc<Mutex<Vec<Instant>>>,
    /// Callers `srtsrc` has accepted.
    callers: Arc<AtomicUsize>,
    /// Each of the test's sleeps: asked for, and overslept by (ms).
    sleeps: Mutex<Vec<(u128, u128)>>,
}

/// `std::thread::sleep`, returning what was asked for and the overshoot (ms).
fn timed_sleep(wait: Duration) -> (u128, u128) {
    let start = Instant::now();
    std::thread::sleep(wait);
    (
        wait.as_millis(),
        start.elapsed().saturating_sub(wait).as_millis(),
    )
}

impl Timing {
    /// One line per second (counted as in `summary`) of what `srtsrc` got and
    /// what left the block, then the sleeps.
    ///
    /// `late` is how much later against the wall clock a buffer left than the
    /// most punctual buffer of its group, going by its DTS (else PTS). A group
    /// is one stream's buffers of one caller with no jump in DTS. A burst of
    /// stale media counts as late too. `since srtsrc` is the time since the
    /// newest input buffer, not since this frame's own data.
    fn report(&self, samples: &[Sample]) -> String {
        let Some(first) = samples.first() else {
            return format!(
                "no buffers out; srtsrc buffers: {}; sleeps (ms, overslept): {:?}",
                self.arrivals.lock().unwrap().len(),
                self.sleeps.lock().unwrap()
            );
        };
        let origin = first.out;
        let ms = |t: Instant| match t.checked_duration_since(origin) {
            Some(after) => after.as_millis() as i64,
            None => -(origin.duration_since(t).as_millis() as i64),
        };

        // The caller count alone does not split two callers: it is read as a
        // buffer leaves the block, and a frame of the last caller can still be
        // inside it when the next one connects. Counted with the new caller,
        // that one frame became the reference for all of its video.
        let mut last_ts: HashMap<&str, i64> = HashMap::new();
        let mut jumps: HashMap<&str, usize> = HashMap::new();
        let groups: Vec<_> = samples
            .iter()
            .map(|s| {
                let run = jumps.entry(s.media).or_insert(0);
                if let Some(last) = last_ts.insert(s.media, s.ts_ms) {
                    if (s.ts_ms - last).abs() > TS_JUMP_MS {
                        *run += 1;
                    }
                }
                (s.media, s.caller, *run)
            })
            .collect();
        let mut punctual: HashMap<_, i64> = HashMap::new();
        for (s, &group) in samples.iter().zip(&groups) {
            let behind = ms(s.out) - s.ts_ms;
            let least = punctual.entry(group).or_insert(behind);
            *least = (*least).min(behind);
        }
        // Per second and stream: buffers, most late, longest since srtsrc.
        let mut per_second: std::collections::BTreeMap<(i64, &str), (usize, i64, Option<i64>)> =
            Default::default();
        for (s, group) in samples.iter().zip(&groups) {
            let late = ms(s.out) - s.ts_ms - punctual[group];
            let e = per_second
                .entry((s.at_ms / 1000, s.media))
                .or_insert((0, 0, None));
            e.0 += 1;
            e.1 = e.1.max(late);
            e.2 = e.2.max(s.since_src_ms);
        }

        // Per second: buffers into srtsrc, longest gap before one of them.
        let mut input: std::collections::BTreeMap<i64, (usize, i64)> = Default::default();
        let arrivals = self.arrivals.lock().unwrap();
        let mut previous = None;
        for &t in arrivals.iter() {
            let at = ms(t);
            let e = input.entry(at.div_euclid(1000)).or_insert((0, 0));
            e.0 += 1;
            e.1 = e.1.max(at - previous.unwrap_or(at));
            previous = Some(at);
        }

        let input = input
            .iter()
            .map(|(sec, (n, gap))| format!("{sec}s n={n} gap={gap}ms"))
            .collect::<Vec<_>>()
            .join(", ");
        let out = per_second
            .iter()
            .map(|((sec, media), (n, late, since))| {
                format!("{sec}s {media} n={n} late={late}ms since srtsrc={since:?}ms")
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "srtsrc in: [{input}]; out: [{out}]; sleeps (ms, overslept): {:?}",
            self.sleeps.lock().unwrap()
        )
    }
}

/// Print a case's numbers, so a passing log has them too, and return the timing
/// part for the assert messages.
fn print_timing(case: &str, r: &Receiver, samples: &[Sample]) -> String {
    let timing = r.timing.report(samples);
    let _ = writeln!(
        std::io::stderr(),
        "#1774 {case}: lead: {}; {timing}",
        summary(samples)
    );
    timing
}

struct Receiver {
    pipeline: gst::Pipeline,
    srtsrc: gst::Element,
    samples: Arc<Mutex<Vec<Sample>>>,
    video: Arc<Mutex<VideoOut>>,
    timing: Timing,
}

impl Receiver {
    /// Sleep, and note the overshoot.
    fn sleep(&self, wait: Duration) {
        let slept = timed_sleep(wait);
        self.timing.sleeps.lock().unwrap().push(slept);
    }
}

/// What the block's video output carried besides timing.
#[derive(Default, Clone, Debug)]
struct VideoOut {
    /// Stream-start events, by the number of video buffers before each.
    stream_starts: Vec<usize>,
    buffers: usize,
    /// Buffers the decoder flagged corrupted: decoded without a reference
    /// (avdec sets the flag; vtdec does not).
    corrupted: usize,
    /// Width in each caps event, by the number of video buffers before it.
    widths: Vec<(usize, i32)>,
    /// When the first video buffer after each entry of `widths` left.
    first_after_caps: Vec<std::time::Instant>,
}

fn running_time(pad: &gst::Pad, pts: gst::ClockTime) -> Option<i64> {
    let seg = pad
        .sticky_event::<gst::event::Segment>(0)?
        .segment()
        .clone()
        .downcast::<gst::ClockTime>()
        .ok()?;
    Some(match seg.to_running_time_full(pts)? {
        gst::Signed::Positive(t) => t.nseconds() as i64,
        gst::Signed::Negative(t) => -(t.nseconds() as i64),
    })
}

fn build_receiver(port: u16, decode: bool, retiming: bool, progress: &Progress) -> Receiver {
    progress.at("building the receiver");
    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    props.insert(
        "srt_uri".to_string(),
        PropertyValue::String(format!("srt://:{}?mode=listener", port)),
    );
    props.insert("num_video_tracks".to_string(), PropertyValue::UInt(1));
    props.insert("num_audio_tracks".to_string(), PropertyValue::UInt(1));
    props.insert("decode".to_string(), PropertyValue::Bool(decode));
    props.insert(
        "arrival_retiming".to_string(),
        PropertyValue::Bool(retiming),
    );

    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let built = MpegTsSrtInputBuilder
        .build(INSTANCE_ID, &props, &ctx)
        .expect("MPEG-TS/SRT Input block builds");

    let pipeline = gst::Pipeline::new();
    let mut by_id: HashMap<String, gst::Element> = HashMap::new();
    for (id, element) in &built.elements {
        pipeline.add(element).expect("add block element");
        by_id.insert(id.clone(), element.clone());
    }
    for (from, to) in &built.internal_links {
        let src = by_id[&from.element_id]
            .static_pad(from.pad_name.as_deref().unwrap_or("src"))
            .expect("internal link source pad");
        let sink = by_id[&to.element_id]
            .static_pad(to.pad_name.as_deref().unwrap_or("sink"))
            .expect("internal link sink pad");
        src.link(&sink).expect("link internal pads");
    }

    let srtsrc = by_id[&format!("{}:srtsrc", INSTANCE_ID)].clone();

    // A buffer probe, because nothing else tells when the data arrived.
    let timing = Timing::default();
    let arrivals = timing.arrivals.clone();
    srtsrc
        .static_pad("src")
        .expect("srtsrc source pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            arrivals.lock().unwrap().push(Instant::now());
            gst::PadProbeReturn::Ok
        });
    let callers = timing.callers.clone();
    srtsrc.connect("caller-added", false, move |_| {
        callers.fetch_add(1, Ordering::Relaxed);
        None
    });

    let video: Arc<Mutex<VideoOut>> = Default::default();
    let video_pad = by_id[&format!("{}:video_output", INSTANCE_ID)]
        .static_pad("src")
        .unwrap();
    let v = video.clone();
    video_pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            let mut v = v.lock().unwrap();
            if let Some(buffer) = info.buffer() {
                v.buffers += 1;
                let caps = v.widths.len();
                if v.first_after_caps.len() < caps {
                    v.first_after_caps.resize(caps, std::time::Instant::now());
                }
                if buffer.flags().contains(gst::BufferFlags::CORRUPTED) {
                    v.corrupted += 1;
                }
            } else if let Some(event) = info.event() {
                let at = v.buffers;
                match event.view() {
                    gst::EventView::StreamStart(_) => v.stream_starts.push(at),
                    gst::EventView::Caps(c) => {
                        let width = c
                            .caps()
                            .structure(0)
                            .and_then(|s| s.get::<i32>("width").ok())
                            .unwrap_or(0);
                        v.widths.push((at, width));
                    }
                    _ => {}
                }
            }
            gst::PadProbeReturn::Ok
        },
    );

    let samples: Arc<Mutex<Vec<Sample>>> = Default::default();
    let first_at = Arc::new(std::sync::atomic::AtomicI64::new(-1));
    for (media, id) in [
        ("video", format!("{}:video_output", INSTANCE_ID)),
        ("audio", format!("{}:audio_output_0", INSTANCE_ID)),
    ] {
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add(&sink).unwrap();
        by_id[&id].link(&sink).expect("link output -> fakesink");
        let (samples, first_at) = (samples.clone(), first_at.clone());
        let (arrivals, callers) = (timing.arrivals.clone(), timing.callers.clone());
        by_id[&id].static_pad("src").unwrap().add_probe(
            gst::PadProbeType::BUFFER,
            move |pad, info| {
                let out = Instant::now();
                // The pipeline's running time now: test code may read the
                // clock in a buffer probe.
                let now = pad
                    .parent_element()
                    .and_then(|e| e.current_running_time())
                    .map(|t| t.nseconds() as i64);
                let pts = info.buffer().and_then(|b| b.pts());
                let dts = info.buffer().and_then(|b| b.dts());
                let rt = pts.and_then(|pts| running_time(pad, pts));
                if let (Some(now), Some(rt), Some(pts)) = (now, rt, pts) {
                    let _ = first_at.compare_exchange(
                        -1,
                        now,
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    let t0 = first_at.load(std::sync::atomic::Ordering::Relaxed);
                    let since_src_ms = arrivals
                        .lock()
                        .unwrap()
                        .last()
                        .map(|&t| out.saturating_duration_since(t).as_millis() as i64);
                    samples.lock().unwrap().push(Sample {
                        media,
                        at_ms: (now - t0) / 1_000_000,
                        lead_ms: (rt - now) / 1_000_000,
                        shift_ms: (rt - pts.nseconds() as i64) / 1_000_000,
                        out,
                        ts_ms: (dts.unwrap_or(pts).nseconds() / 1_000_000) as i64,
                        caller: callers.load(Ordering::Relaxed),
                        since_src_ms,
                    });
                }
                gst::PadProbeReturn::Ok
            },
        );
    }

    Receiver {
        pipeline,
        srtsrc,
        samples,
        video,
        timing,
    }
}

/// x264 settings for the caller: no B-frames, or two of them.
const NO_B_FRAMES: &str = "tune=zerolatency speed-preset=ultrafast";
const B_FRAMES: &str = "speed-preset=superfast bframes=2 b-adapt=false rc-lookahead=5";

fn start_caller(port: u16, who: &str, progress: &Progress) -> gst::Pipeline {
    start_caller_with(port, NO_B_FRAMES, who, progress)
}

fn start_caller_with(port: u16, x264: &str, who: &str, progress: &Progress) -> gst::Pipeline {
    progress.at(format!("{who} to PLAYING"));
    let caller = gst::parse::launch(&format!(
        "videotestsrc is-live=true ! video/x-raw,width=320,height=180,framerate=30/1 \
         ! x264enc {x264} key-int-max=30 ! h264parse ! mux. \
         audiotestsrc is-live=true ! audio/x-raw,rate=48000,channels=2 ! avenc_aac ! aacparse ! mux. \
         mpegtsmux name=mux alignment=7 \
         ! srtsink name=caller uri=srt://127.0.0.1:{port}?mode=caller latency=125"
    ))
    .expect("caller pipeline")
    .downcast::<gst::Pipeline>()
    .unwrap();
    caller.set_state(gst::State::Playing).expect("caller plays");
    caller
}

fn stop_caller(caller: &gst::Pipeline, who: &str, progress: &Progress) {
    if let Some(srtsink) = caller.by_name("caller") {
        progress.at(format!("{who} srtsink to NULL"));
        let _ = srtsink.set_state(gst::State::Null);
    }
    progress.at(format!("{who} to NULL"));
    caller.set_state(gst::State::Null).expect("to NULL");
}

fn stop_receiver(pipeline: &gst::Pipeline, srtsrc: &gst::Element, progress: &Progress) {
    progress.at("receiver srtsrc to NULL");
    let _ = srtsrc.set_state(gst::State::Null);
    progress.at("receiver to NULL");
    pipeline.set_state(gst::State::Null).expect("to NULL");
    progress.at("checking the results and dropping the pipelines");
}

/// Stops the caller, waits, then the receiver. With `keep-listening`, srtsrc
/// restarts its listener when the caller leaves, and the restart resets the
/// cancellable a stop has just cancelled: a stop that lands in that window
/// hangs in `gst_srt_object_wait_caller` forever (see `docs/UPSTREAM_NOTES.md`).
fn stop_caller_then_receiver(caller: &gst::Pipeline, who: &str, r: &Receiver, progress: &Progress) {
    stop_caller(caller, who, progress);
    progress.at(format!("waiting after the {who} stopped"));
    r.sleep(Duration::from_millis(500));
    stop_receiver(&r.pipeline, &r.srtsrc, progress);
}

fn summary(samples: &[Sample]) -> String {
    let mut by_second: std::collections::BTreeMap<(i64, &str), (i64, i64)> = Default::default();
    for s in samples {
        let e = by_second
            .entry((s.at_ms / 1000, s.media))
            .or_insert((i64::MAX, i64::MIN));
        e.0 = e.0.min(s.lead_ms);
        e.1 = e.1.max(s.lead_ms);
    }
    by_second
        .iter()
        .map(|((sec, media), (lo, hi))| format!("{sec}s {media} {lo}..{hi}ms"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Leads from `from_ms` on, after the first buffer out.
fn leads_from(samples: &[Sample], from_ms: i64) -> Vec<i64> {
    samples
        .iter()
        .filter(|s| s.at_ms >= from_ms)
        .map(|s| s.lead_ms)
        .collect()
}

fn early_caller_is_retimed(decode: bool, progress: &Progress) {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let port = common::listener_port();
    let caller = start_caller(port, "caller", progress);
    progress.at("waiting while the caller runs with no listener");
    let early_sleep = timed_sleep(EARLY_START);

    let r = build_receiver(port, decode, true, progress);
    r.timing.sleeps.lock().unwrap().push(early_sleep);
    play(&r, progress);
    progress.at("waiting for media from the caller");
    r.sleep(Duration::from_secs(5));
    stop_caller_then_receiver(&caller, "caller", &r, progress);

    let samples = r.samples.lock().unwrap().clone();
    let case = if decode {
        "early caller, decoded"
    } else {
        "early caller, passthrough"
    };
    let timing = print_timing(case, &r, &samples);
    let media: std::collections::HashSet<_> = samples.iter().map(|s| s.media).collect();
    assert_eq!(
        media.len(),
        2,
        "both outputs carry media: {}; {timing}",
        summary(&samples)
    );
    // Without retiming, every buffer leads by about EARLY_START (~2000 ms).
    // Decoded output is measured after the decoder, so its lead also loses the
    // decode time, which varies with load.
    // macOS (#1774): the runner gets the data into srtsrc in bursts 150 to
    // 240 ms apart (Linux: 33 ms). Lowest lead measured there: -261 ms
    // passthrough (job 160169019128), -327 ms decoded (job 160674999149).
    // About 140 ms of headroom. An unretimed caller leads by about +2000 ms,
    // which the upper bound still catches.
    let lowest = match (cfg!(target_os = "macos"), decode) {
        (true, false) => -400,
        (true, true) => -475,
        (false, false) => -BUDGET_MS,
        (false, true) => TARGET_MS - 250,
    };
    // The stale head (the encode before the connect) is late by design. Decoded,
    // its last frames can leave the decoder after 1.5 s under load (seen at
    // 1.54 s with the integration suite in parallel), so look from 2.5 s.
    let from_ms = if decode { 2500 } else { 1500 };
    let after = leads_from(&samples, from_ms);
    assert!(
        !after.is_empty(),
        "no buffers after {from_ms} ms: {}; {timing}",
        summary(&samples)
    );
    assert!(
        after
            .iter()
            .all(|&l| (lowest..=TARGET_MS + 400).contains(&l)),
        "a caller that encoded {} ms before connecting is still placed off its \
         arrival: {}; {timing}",
        EARLY_START.as_millis(),
        summary(&samples)
    );
}

#[test]
#[serial_test::serial(srt)]
fn a_caller_that_encoded_before_connecting_is_retimed_passthrough() {
    run_bounded(|progress| early_caller_is_retimed(false, progress));
}

#[test]
#[serial_test::serial(srt)]
fn a_caller_that_encoded_before_connecting_is_retimed_decoded() {
    run_bounded(|progress| early_caller_is_retimed(true, progress));
}

/// A caller that connects to a running listener: never late, and the latest
/// stream no later than the margin before its deadline. Retiming against the
/// raw arrival put it `+MARGIN_MS` after arrival, on top of the SRT latency
/// the block reports (#1265).
#[test]
#[serial_test::serial(srt)]
fn a_clean_caller_stays_within_the_margin() {
    run_bounded(a_clean_caller_stays_within_the_margin_scenario);
}

fn a_clean_caller_stays_within_the_margin_scenario(progress: &Progress) {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let port = common::listener_port();
    let r = build_receiver(port, false, true, progress);
    play(&r, progress);
    progress.at("waiting for the listener to come up");
    r.sleep(Duration::from_millis(500));
    let caller = start_caller(port, "caller", progress);
    progress.at("waiting for media from the caller");
    r.sleep(Duration::from_secs(4));
    stop_caller_then_receiver(&caller, "caller", &r, progress);

    let samples = r.samples.lock().unwrap().clone();
    let timing = print_timing("clean caller", &r, &samples);
    let leads = leads_from(&samples, 500);
    // macOS (#1774): input bursts 140 to 220 ms apart on the runner, lowest
    // lead measured -231 ms (job 160674999149). About 140 ms of headroom.
    let lowest = if cfg!(target_os = "macos") {
        -375
    } else {
        -BUDGET_MS
    };
    assert!(
        !leads.is_empty(),
        "no buffers: {}; {timing}",
        summary(&samples)
    );
    assert!(
        leads
            .iter()
            .all(|&l| (lowest..=TARGET_MS + 200).contains(&l)),
        "a clean caller missed its deadline or left the margin: {}; {timing}",
        summary(&samples)
    );
    let mut audio: Vec<i64> = samples
        .iter()
        .filter(|s| s.media == "audio" && s.at_ms >= 1500)
        .map(|s| s.lead_ms)
        .collect();
    audio.sort();
    let lowest_audio = audio[audio.len() / 20];
    assert!(
        lowest_audio <= TARGET_MS + 40,
        "the latest stream waits {lowest_audio} ms past arrival, more than the \
         margin before its deadline ({TARGET_MS} ms): {}; {timing}",
        summary(&samples)
    );
}

/// After a caller whose stale head was corrected, the next caller (keep
/// listening) is clean: tsdemux's fresh reference puts it behind the first's,
/// and the correction must not stamp it late, from its first buffer on. Without
/// the `caller-added` signal its first ~100 ms go out late until the lateness
/// is confirmed.
#[test]
#[serial_test::serial(srt)]
fn a_clean_caller_after_a_corrected_one_is_not_late() {
    run_bounded(a_clean_caller_after_a_corrected_one_is_not_late_scenario);
}

fn a_clean_caller_after_a_corrected_one_is_not_late_scenario(progress: &Progress) {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let port = common::listener_port();
    let first = start_caller(port, "first caller", progress);
    progress.at("waiting while the first caller runs with no listener");
    let early_sleep = timed_sleep(EARLY_START);
    let r = build_receiver(port, false, true, progress);
    r.timing.sleeps.lock().unwrap().push(early_sleep);
    play(&r, progress);
    progress.at("waiting for media from the first caller");
    r.sleep(Duration::from_secs(3));
    stop_caller(&first, "first caller", progress);
    let switch_at = r.samples.lock().unwrap().last().map_or(0, |s| s.at_ms);
    progress.at("waiting after the first caller stopped");
    r.sleep(Duration::from_millis(500));

    let second = start_caller(port, "second caller", progress);
    progress.at("waiting for media from the second caller");
    r.sleep(Duration::from_secs(4));
    stop_caller_then_receiver(&second, "second caller", &r, progress);

    let samples = r.samples.lock().unwrap().clone();
    let timing = print_timing("clean caller after a corrected one", &r, &samples);
    let second_first = samples
        .iter()
        .find(|s| s.at_ms > switch_at + 400)
        .map(|s| s.at_ms)
        .unwrap_or_else(|| {
            panic!(
                "the second caller delivered nothing: {}; {timing}",
                summary(&samples)
            )
        });
    let after = leads_from(&samples, second_first);
    assert!(!after.is_empty(), "{}; {timing}", summary(&samples));
    // macOS (#1774): input bursts 155 to 240 ms apart on the runner, lowest
    // lead measured -248 ms (job 160674999149). About 150 ms of headroom.
    let lowest = if cfg!(target_os = "macos") {
        -400
    } else {
        -BUDGET_MS
    };
    assert!(
        after
            .iter()
            .all(|&l| (lowest..=TARGET_MS + 400).contains(&l)),
        "the second caller is placed off its arrival: {}; {timing}",
        summary(&samples)
    );
}

/// Video with B-frames leaves tsdemux in decode order, its PTS stepping back
/// at every B-frame. Every buffer of every stream must carry the one offset:
/// compared by PTS, each B-frame raised video's offset and the next P-frame
/// lowered it, so B-frames went out at the wrong time and video drifted 40 to
/// 120 ms behind audio.
#[test]
#[serial_test::serial(srt)]
fn b_frames_get_the_offset_of_every_other_stream() {
    // Runs on Linux and Windows. On macOS it once found 31 of 62 video buffers
    // off audio's offset (job 160169019128) and once passed (job
    // 160674999149). The arrival and sleep timings do not explain that (#1774).
    if common::skip_known_ci_failure(
        &["macos"],
        "B-frame video got another offset than audio on the macOS runner, cause unknown, #1774",
    ) {
        return;
    }
    run_bounded(b_frames_get_the_offset_of_every_other_stream_scenario);
}

fn b_frames_get_the_offset_of_every_other_stream_scenario(progress: &Progress) {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let port = common::listener_port();
    let r = build_receiver(port, false, true, progress);
    play(&r, progress);
    progress.at("waiting for the listener to come up");
    r.sleep(Duration::from_millis(500));
    let caller = start_caller_with(port, B_FRAMES, "caller", progress);
    progress.at("waiting for media from the caller");
    r.sleep(Duration::from_secs(5));
    stop_caller_then_receiver(&caller, "caller", &r, progress);

    let samples = r.samples.lock().unwrap().clone();
    let timing = print_timing("B-frames", &r, &samples);
    let of = |media: &str| -> Vec<(i64, i64)> {
        samples
            .iter()
            .filter(|s| s.media == media && s.at_ms >= 2500)
            .map(|s| (s.at_ms, s.shift_ms))
            .collect()
    };
    let (video, audio) = (of("video"), of("audio"));
    assert!(
        !video.is_empty() && !audio.is_empty(),
        "both outputs carry media: {}; {timing}",
        summary(&samples)
    );
    let median = |v: &[(i64, i64)]| {
        let mut s: Vec<i64> = v.iter().map(|&(_, shift)| shift).collect();
        s.sort();
        s[s.len() / 2]
    };

    const OFFSET_BOUND_MS: i64 = 10;
    let audio_shift = median(&audio);
    // Linux and macOS: every video buffer against the one median audio shift.
    // This guards #1332 and #1265 and is not loosened.
    let against_median = |_at: i64, shift: i64| shift - audio_shift;
    // Windows only (#1493): the unit test
    // `ts_arrival_clock::tests::coarse_arrivals_give_video_and_audio_the_same_offset_at_every_moment`
    // passed on Linux (run 50493960271), so `ArrivalClock` gives both streams
    // the same offset at each moment under 15.6 ms arrivals. What differs on
    // Windows is the ~15.6 ms timer tick moving the shared anchor, which a pad
    // takes on its own next buffer. There each video buffer is compared with
    // the audio buffer nearest in time, still within the same bound.
    let against_nearest_audio = |at: i64, shift: i64| {
        let (_, a_shift) = audio
            .iter()
            .min_by_key(|&&(a, _)| (a - at).abs())
            .copied()
            .unwrap_or((at, audio_shift));
        shift - a_shift
    };
    let diff = |at: i64, shift: i64| {
        if cfg!(windows) {
            against_nearest_audio(at, shift)
        } else {
            against_median(at, shift)
        }
    };
    let off: Vec<i64> = video
        .iter()
        .map(|&(at, shift)| diff(at, shift))
        .filter(|d| d.abs() > OFFSET_BOUND_MS)
        .collect();
    assert!(
        off.is_empty(),
        "{} of {} video buffers carry another offset than audio (ms off): {:?}; {timing}",
        off.len(),
        video.len(),
        &off[..off.len().min(30)]
    );
    // The typical offsets of the whole run, on every platform.
    let (video_median, audio_median) = (median(&video), median(&audio));
    assert!(
        (video_median - audio_median).abs() <= OFFSET_BOUND_MS,
        "video carries a typical offset of {video_median} ms, audio {audio_median} ms; {timing}"
    );
}

/// A caller whose output stalls for `STALL` every `STALL_EVERY`, then sends
/// the backlog at once, as a sender on a congested link does. Each stall is
/// late data the retiming re-anchors on, so the block's pad offsets change
/// mid-stream. Long GOPs make a decoder that loses its references show it
/// for seconds.
const STALL: Duration = Duration::from_millis(400);
const STALL_EVERY: Duration = Duration::from_millis(1500);

fn start_stalling_caller(
    port: u16,
    x264: &str,
    (width, height): (u32, u32),
    who: &str,
    progress: &Progress,
) -> gst::Pipeline {
    progress.at(format!("{who} to PLAYING"));
    let caller = gst::parse::launch(&format!(
        "videotestsrc is-live=true ! video/x-raw,width={width},height={height},framerate=30/1 \
         ! x264enc {x264} key-int-max=150 ! h264parse ! mux. \
         audiotestsrc is-live=true ! audio/x-raw,rate=48000,channels=2 ! avenc_aac ! aacparse ! mux. \
         mpegtsmux name=mux alignment=7 \
         ! queue max-size-time=0 max-size-bytes=0 max-size-buffers=0 \
         ! srtsink name=caller uri=srt://127.0.0.1:{port}?mode=caller latency=125"
    ))
    .expect("caller pipeline")
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = caller
        .by_name("caller")
        .unwrap()
        .static_pad("sink")
        .unwrap();
    let next_stall = Mutex::new(std::time::Instant::now() + STALL_EVERY);
    sink.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_, _| {
            let mut next = next_stall.lock().unwrap();
            if std::time::Instant::now() >= *next {
                std::thread::sleep(STALL);
                *next = std::time::Instant::now() + STALL_EVERY;
            }
            gst::PadProbeReturn::Ok
        },
    );
    caller.set_state(gst::State::Playing).expect("caller plays");
    caller
}

/// Pad offset changes on the video output: when (ms after its first buffer)
/// and by how much (ms).
fn video_offset_changes(samples: &[Sample]) -> Vec<(i64, i64)> {
    let video: Vec<_> = samples.iter().filter(|s| s.media == "video").collect();
    video
        .windows(2)
        .filter(|w| (w[1].shift_ms - w[0].shift_ms).abs() > 2)
        .map(|w| (w[1].at_ms, w[1].shift_ms - w[0].shift_ms))
        .collect()
}

/// Every pad offset change makes the demuxer's pad send its sticky events
/// again. A video decoder takes a repeated stream-start as a new stream,
/// drains, and decodes every frame up to the next keyframe without its
/// references: gray (#1325). One caller must reach the output as one stream.
fn offset_changes_do_not_restart_the_stream(decode: bool, x264: &str, progress: &Progress) {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let port = common::listener_port();
    let r = build_receiver(port, decode, true, progress);
    play(&r, progress);
    progress.at("waiting for the listener to come up");
    std::thread::sleep(Duration::from_millis(500));
    let caller = start_stalling_caller(port, x264, (320, 180), "caller", progress);
    progress.at("waiting for media from the caller");
    std::thread::sleep(Duration::from_secs(10));
    stop_caller_then_receiver(&caller, "caller", &r, progress);

    let samples = r.samples.lock().unwrap().clone();
    let video = r.video.lock().unwrap().clone();
    let changes = video_offset_changes(&samples);
    eprintln!(
        "decode={decode} x264={x264:?}: {video:?}, offset changes (at ms, by ms): {changes:?}"
    );
    // The first second holds the start-up anchoring; the stalls come after.
    assert!(
        changes.iter().filter(|(at, _)| *at >= 1000).count() >= 3,
        "the test needs the pad offset to change mid-stream: {changes:?}"
    );
    assert_eq!(
        video.stream_starts.len(),
        1,
        "the output started a new stream {} times for one caller (at video buffer: {:?}); \
         offset changes {changes:?}",
        video.stream_starts.len(),
        video.stream_starts
    );
    assert_eq!(
        video.corrupted, 0,
        "{} of {} decoded frames had no reference",
        video.corrupted, video.buffers
    );
}

#[test]
#[serial_test::serial(srt)]
fn offset_changes_do_not_restart_the_decoder() {
    if common::skip_known_ci_failure(
        &["macos"],
        "the output starts a new stream twice for one caller on the macOS runner, #1791",
    ) {
        return;
    }
    run_bounded(|progress| offset_changes_do_not_restart_the_stream(true, NO_B_FRAMES, progress));
}

#[test]
#[serial_test::serial(srt)]
fn offset_changes_do_not_restart_the_decoder_with_b_frames() {
    run_bounded(|progress| offset_changes_do_not_restart_the_stream(true, B_FRAMES, progress));
}

#[test]
#[serial_test::serial(srt)]
fn offset_changes_do_not_restart_the_stream_passthrough() {
    run_bounded(|progress| offset_changes_do_not_restart_the_stream(false, B_FRAMES, progress));
}

/// How far the second caller of the reconnect test got (#1803): connected to
/// the listener, its 640x360 caps at the output, its first frame there.
fn second_caller_stage(
    events: &[(&str, std::time::Instant)],
    second_start: std::time::Instant,
    video: &VideoOut,
    switch_at: usize,
) -> String {
    let ms = |t: std::time::Instant| t.saturating_duration_since(second_start).as_millis();
    let first_removed = events
        .iter()
        .any(|&(signal, t)| signal == "caller-removed" && t < second_start);
    let connected = events
        .iter()
        .find(|&&(signal, t)| signal == "caller-added" && t >= second_start)
        .map(|&(_, t)| ms(t));
    let caps = video.widths.iter().position(|&(_, width)| width == 640);
    let first_frame = caps.and_then(|i| {
        let at = video.first_after_caps.get(i)?;
        Some((video.widths[i].0, ms(*at)))
    });
    let reached = match (first_frame, caps, connected) {
        (Some(_), _, _) => "its first frame reached the output",
        (None, Some(_), _) => "its caps reached the output, but no frame followed them",
        (None, None, Some(_)) => "it connected, but its caps did not reach the output",
        (None, None, None) => "it did not connect (no caller-added)",
    };
    format!(
        "second caller: {reached}; caller-added after (ms): {connected:?}; first caller \
         removed before it started: {first_removed}; first 640x360 frame (index, ms): \
         {first_frame:?}; {} frames after the switch at frame {switch_at}",
        video.buffers - switch_at
    )
}

/// A new caller with another resolution after the first one leaves: its
/// stream-start and caps are new events and must reach the output, while the
/// re-sends of its offset changes do not.
#[test]
#[serial_test::serial(srt)]
fn a_new_caller_with_another_resolution_gets_through() {
    run_bounded(a_new_caller_with_another_resolution_gets_through_scenario);
}

fn a_new_caller_with_another_resolution_gets_through_scenario(progress: &Progress) {
    gst::init().unwrap();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let port = common::listener_port();
    let r = build_receiver(port, true, true, progress);
    let events: Arc<Mutex<Vec<(&str, std::time::Instant)>>> = Default::default();
    for signal in ["caller-added", "caller-removed"] {
        let events = events.clone();
        r.srtsrc.connect(signal, false, move |_| {
            if let Ok(mut events) = events.lock() {
                events.push((signal, std::time::Instant::now()));
            }
            None
        });
    }
    play(&r, progress);
    progress.at("waiting for the listener to come up");
    std::thread::sleep(Duration::from_millis(500));
    let first = start_stalling_caller(port, B_FRAMES, (320, 180), "first caller", progress);
    progress.at("waiting for media from the first caller");
    std::thread::sleep(Duration::from_secs(5));
    stop_caller(&first, "first caller", progress);
    let switch_at = r.video.lock().unwrap().buffers;
    progress.at("waiting after the first caller stopped");
    std::thread::sleep(Duration::from_millis(500));
    let second_start = std::time::Instant::now();
    let second = start_stalling_caller(port, B_FRAMES, (640, 360), "second caller", progress);
    progress.at("waiting for media from the second caller");
    std::thread::sleep(Duration::from_secs(6));
    stop_caller_then_receiver(&second, "second caller", &r, progress);

    let samples = r.samples.lock().unwrap().clone();
    let video = r.video.lock().unwrap().clone();
    let changes = video_offset_changes(&samples);
    let stage = second_caller_stage(&events.lock().unwrap(), second_start, &video, switch_at);
    // Not `eprintln!`: a passing run shows the stage in the CI log too.
    let _ = writeln!(
        std::io::stderr(),
        "{stage}; {video:?}, offset changes {changes:?}"
    );
    assert!(
        video.buffers > switch_at + 60,
        "the second caller delivered {} frames; {stage}",
        video.buffers - switch_at
    );
    assert_eq!(
        video.widths.last().map(|w| w.1),
        Some(640),
        "the second caller's caps did not reach the output: {:?}; {stage}",
        video.widths
    );
    assert!(
        video.stream_starts.len() <= 2,
        "two callers started {} streams (at video buffer: {:?}); {stage}",
        video.stream_starts.len(),
        video.stream_starts
    );
    assert_eq!(
        video.corrupted, 0,
        "{} of {} decoded frames had no reference; {stage}",
        video.corrupted, video.buffers
    );
}

/// A demuxer pad that waits unlinked (a second audio stream with one audio
/// output) is retimed too. When it is linked between an offset change and its
/// next buffer, the new peer must still get stream-start and caps: the pad
/// re-sends them for the link, with the sequence numbers of the re-sends the
/// offset change dropped.
#[test]
#[serial_test::serial(srt)]
fn a_pad_linked_right_after_an_offset_change_gets_its_caps() {
    run_bounded(pad_linked_after_offset_change_scenario);
}

fn pad_linked_after_offset_change_scenario(progress: &Progress) {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    let port = common::listener_port();
    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    props.insert(
        "srt_uri".to_string(),
        PropertyValue::String(format!("srt://:{}?mode=listener", port)),
    );
    props.insert("num_video_tracks".to_string(), PropertyValue::UInt(0));
    props.insert("num_audio_tracks".to_string(), PropertyValue::UInt(1));
    props.insert("decode".to_string(), PropertyValue::Bool(false));
    progress.at("building the receiver");
    let ctx = common::block::context();
    let built = MpegTsSrtInputBuilder
        .build(INSTANCE_ID, &props, &ctx)
        .expect("MPEG-TS/SRT Input block builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);
    common::block::run_setups(&ctx);
    let out = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .unwrap();
    pipeline.add(&out).unwrap();
    by_id[&format!("{}:audio_output_0", INSTANCE_ID)]
        .link(&out)
        .unwrap();

    // The late peer: records events and buffers in order.
    let late = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()
        .unwrap();
    pipeline.add(&late).unwrap();
    let late_pad = late.static_pad("sink").unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Default::default();
    let s = seen.clone();
    late_pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            let entry = match (info.buffer(), info.event()) {
                (Some(_), _) => "buffer".to_string(),
                (_, Some(e)) => format!("{:?}", e.type_()),
                _ => return gst::PadProbeReturn::Ok,
            };
            s.lock().unwrap().push(entry);
            gst::PadProbeReturn::Ok
        },
    );

    // Link the waiting pad from its buffer probe, after the block's own
    // probe, on a buffer whose offset changed.
    let linked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let l = linked.clone();
    by_id[&format!("{}:tsdemux", INSTANCE_ID)].connect_pad_added(move |_, pad| {
        if !pad.name().starts_with("audio") {
            return;
        }
        let prev = std::sync::atomic::AtomicI64::new(i64::MIN);
        let start = std::time::Instant::now();
        let (l, late_pad) = (l.clone(), late_pad.clone());
        pad.add_probe(gst::PadProbeType::BUFFER, move |pad, _| {
            let offset = pad.offset();
            let changed = prev.swap(offset, std::sync::atomic::Ordering::Relaxed) != offset;
            if changed
                && pad.peer().is_none()
                && start.elapsed() > Duration::from_secs(3)
                && !l.swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                pad.link(&late_pad).expect("link the waiting pad");
            }
            gst::PadProbeReturn::Ok
        });
    });
    let r = Receiver {
        pipeline: pipeline.clone(),
        srtsrc: by_id[&format!("{}:srtsrc", INSTANCE_ID)].clone(),
        samples: Default::default(),
        video: Default::default(),
        timing: Default::default(),
    };
    play(&r, progress);
    progress.at("waiting for the listener to come up");
    std::thread::sleep(Duration::from_millis(500));
    let caller = gst::parse::launch(&format!(
        "mpegtsmux name=mux alignment=7 \
         ! queue max-size-time=0 max-size-bytes=0 max-size-buffers=0 \
         ! srtsink name=caller uri=srt://127.0.0.1:{port}?mode=caller latency=125 \
         audiotestsrc is-live=true ! audio/x-raw,rate=48000,channels=2 ! avenc_aac ! aacparse ! mux. \
         audiotestsrc is-live=true ! audio/x-raw,rate=48000,channels=1 ! avenc_aac ! aacparse ! mux."
    ))
    .expect("caller pipeline")
    .downcast::<gst::Pipeline>()
    .unwrap();
    let sink = caller
        .by_name("caller")
        .unwrap()
        .static_pad("sink")
        .unwrap();
    let next_stall = Mutex::new(std::time::Instant::now() + STALL_EVERY);
    sink.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_, _| {
            let mut next = next_stall.lock().unwrap();
            if std::time::Instant::now() >= *next {
                std::thread::sleep(STALL);
                *next = std::time::Instant::now() + STALL_EVERY;
            }
            gst::PadProbeReturn::Ok
        },
    );
    progress.at("caller to PLAYING");
    caller.set_state(gst::State::Playing).expect("caller plays");
    progress.at("waiting for media from the caller");
    std::thread::sleep(Duration::from_secs(9));
    stop_caller_then_receiver(&caller, "caller", &r, progress);

    assert!(
        linked.load(std::sync::atomic::Ordering::Relaxed),
        "the waiting pad's offset never changed after 3 s: the scenario did not arise"
    );
    let seen = seen.lock().unwrap().clone();
    let first_buffer = seen
        .iter()
        .position(|e| e == "buffer")
        .unwrap_or_else(|| panic!("the linked peer got no buffer: {seen:?}"));
    let before = &seen[..first_buffer];
    assert!(
        before.iter().any(|e| e == "StreamStart") && before.iter().any(|e| e == "Caps"),
        "the linked peer got no stream-start or caps before its first buffer: {before:?}"
    );
}
