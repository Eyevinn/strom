//! TAMS Output in offline mode (#1618): a file written into the store faster
//! than real time.
//!
//! - the segment times are `start_tai` plus running time, one continuous
//!   timerange as long as the file, whose segments carry the flow time in
//!   their MPEG-TS timestamps (#1536);
//! - two flows at once write two sources and do not mix them;
//! - a gateway that answers slowly makes the producer wait: the pipeline's EOS
//!   comes late and nothing is parked on disk while the flow runs;
//! - a stop while the producer waits ends in time, with the stop drains and
//!   without them (a pipeline set to NULL or dropped, which takes no drain).
//!
//! The source is a non-live `videotestsrc` and `audiotestsrc` through the
//! encoders into the block, whose appsinks do not sync, so it runs as fast as
//! it is let, like a Media Player in Playlist mode with `sync=false`. That
//! Media Player bridge itself is not in these tests.
//!
//! The gateway is a stub on a local port, as in `tams_output_test`.

use crate::common;

use axum::extract::{Path, State};
use axum::routing::{post, put};
use axum::{Json, Router};
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::blocks::builtin::tams_output::{segment_dir, TamsOutputBuilder};
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom::events::EventBroadcaster;
use strom_types::PropertyValue;

use gstreamer as gst;
use gstreamer::prelude::*;

const REQUIRED: &[&str] = &[
    "appsink",
    "mpegtsmux",
    "h264parse",
    "x264enc",
    "aacparse",
    "avenc_aac",
    "videotestsrc",
    "audiotestsrc",
    "audioconvert",
    "audioresample",
    "capsfilter",
];

/// One video frame (25 fps), in nanoseconds.
const FRAME_NS: u64 = 40_000_000;
/// One AAC frame at 48 kHz, rounded up, in nanoseconds.
const AUDIO_FRAME_NS: u64 = 22_000_000;
const VIDEO_PID: u16 = 0x41;
const AUDIO_PID: u16 = 0x42;

type Registered = Arc<Mutex<Vec<(String, String)>>>;
type Segments = Arc<Mutex<Vec<(String, axum::body::Bytes)>>>;

#[derive(Clone)]
struct Stub {
    base: String,
    delay: Duration,
    registered: Registered,
    uploads: Arc<Mutex<HashMap<String, axum::body::Bytes>>>,
    segments: Segments,
}

/// A stub gateway whose uploads take `delay` each. Returns its base URL.
fn start_gateway(
    runtime: &tokio::runtime::Runtime,
    delay: Duration,
) -> (String, Registered, Segments) {
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .expect("bind stub gateway");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let registered: Registered = Arc::default();
    let segments: Segments = Arc::default();
    let stub = Stub {
        base: base.clone(),
        delay,
        registered: registered.clone(),
        uploads: Arc::default(),
        segments: segments.clone(),
    };
    let app = Router::new()
        .route("/flows/{id}", put(|| async { axum::http::StatusCode::CREATED }))
        .route(
            "/flows/{id}/storage",
            post(|State(s): State<Stub>, Path(id): Path<String>| async move {
                let object_id = format!("{}-{}", id, uuid::Uuid::new_v4());
                Json(serde_json::json!({ "media_objects": [{
                    "object_id": object_id,
                    "put_url": {
                        "url": format!("{}/upload/{}", s.base, object_id),
                        "content-type": "video/mp2t"
                    }
                }]}))
            }),
        )
        .route(
            "/upload/{obj}",
            put(
                |State(s): State<Stub>,
                 Path(obj): Path<String>,
                 body: axum::body::Bytes| async move {
                    tokio::time::sleep(s.delay).await;
                    s.uploads.lock().unwrap().insert(obj, body);
                    axum::http::StatusCode::OK
                },
            ),
        )
        .route(
            "/flows/{id}/segments",
            post(
                |State(s): State<Stub>,
                 Path(id): Path<String>,
                 Json(body): Json<serde_json::Value>| async move {
                    let tr = body["timerange"].as_str().unwrap_or_default().to_string();
                    let obj = body["object_id"].as_str().unwrap_or_default();
                    if let Some(bytes) = s.uploads.lock().unwrap().remove(obj) {
                        s.segments.lock().unwrap().push((tr.clone(), bytes));
                    }
                    s.registered.lock().unwrap().push((id, tr));
                    axum::http::StatusCode::CREATED
                },
            ),
        )
        .with_state(stub);
    runtime.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, registered, segments)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime")
}

/// Nanoseconds of a TAMS timestamp `<s>:<ns>`.
fn ts_ns(ts: &str) -> u64 {
    let (s, ns) = ts.split_once(':').unwrap_or((ts, "0"));
    s.parse::<u64>().unwrap() * 1_000_000_000 + ns.parse::<u64>().unwrap()
}

/// `(start, end)` of a timerange `[s:ns_s:ns)` in nanoseconds.
fn range_ns(tr: &str) -> (u64, u64) {
    let inner = tr
        .trim_start_matches(['[', '('])
        .trim_end_matches([']', ')']);
    let (start, end) = inner.split_once('_').expect("a bounded timerange");
    (ts_ns(start), ts_ns(end))
}

/// The first PTS (90 kHz, 33 bits) of the PES packets of `pid` in an MPEG-TS
/// segment, read from the PES headers without a demuxer, which would rebase it.
fn first_pts(ts: &[u8], pid: u16) -> Option<u64> {
    for p in ts.as_chunks::<188>().0 {
        assert_eq!(p[0], 0x47, "lost sync");
        let this = ((p[1] as u16 & 0x1f) << 8) | p[2] as u16;
        if this != pid || p[1] & 0x40 == 0 || p[3] & 0x10 == 0 {
            continue;
        }
        let at = if p[3] & 0x20 != 0 {
            5 + p[4] as usize
        } else {
            4
        };
        if at + 14 > 188 || p[at..at + 3] != [0, 0, 1] || p[at + 7] >> 6 < 2 {
            continue;
        }
        let b = &p[at + 9..at + 14];
        return Some(
            (((b[0] as u64 >> 1) & 7) << 30)
                | ((b[1] as u64) << 22)
                | ((b[2] as u64 >> 1) << 15)
                | ((b[3] as u64) << 7)
                | (b[4] as u64 >> 1),
        );
    }
    None
}

/// Whether any PES packet of `pid` is in the segment.
fn has_pid(ts: &[u8], pid: u16) -> bool {
    first_pts(ts, pid).is_some()
}

/// Distance between two 33-bit timestamps, the short way round.
fn apart(a: u64, b: u64) -> u64 {
    const WRAP: u64 = 1 << 33;
    let d = a.wrapping_sub(b) % WRAP;
    d.min(WRAP - d)
}

/// H.264 with B-frames (the segmenter reorders by PTS, see the repo rule on
/// tests of timestamp code), GOP 25.
fn x264_with_bframes() -> gst::Element {
    gst::ElementFactory::make("x264enc")
        .property("key-int-max", 25u32)
        .property("bframes", 2u32)
        .property("b-adapt", false)
        .property("rc-lookahead", 2i32)
        .property("sync-lookahead", 0i32)
        .property("sliced-threads", true)
        .property_from_str("tune", "fastdecode")
        .property_from_str("speed-preset", "ultrafast")
        .build()
        .unwrap()
}

/// One offline write: a TAMS Output in a pipeline fed from a file-like source.
struct OfflineWrite {
    pipeline: gst::Pipeline,
    ctx: BlockBuildContext,
    instance_id: String,
    gateway: String,
    flow_id: uuid::Uuid,
}

impl OfflineWrite {
    /// `frames` video frames at 25 fps and the audio for the same length,
    /// into a TAMS Output with `segment_ms` segments, in offline mode with
    /// `start_tai` (a TAMS timestamp; empty = host TAI at the first buffer).
    fn new(gateway: &str, segment_ms: u64, frames: i32, start_tai: &str) -> Self {
        let pipeline = gst::Pipeline::new();
        let instance_id = format!("tams_offline_{}", uuid::Uuid::new_v4().simple());
        let properties: HashMap<String, PropertyValue> = [
            ("gateway_url", PropertyValue::String(gateway.into())),
            ("segment_duration_ms", PropertyValue::UInt(segment_ms)),
            ("container", PropertyValue::String("mpegts".into())),
            ("num_video_tracks", PropertyValue::UInt(1)),
            ("num_audio_tracks", PropertyValue::UInt(1)),
            ("offline", PropertyValue::Bool(true)),
            ("offline_start_tai", PropertyValue::String(start_tai.into())),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let ctx = BlockBuildContext::new(vec![], "all".to_string());
        let built = TamsOutputBuilder
            .build(&instance_id, &properties, &ctx)
            .expect("TAMS Output block builds in offline mode");
        for (_, element) in &built.elements {
            pipeline.add(element).unwrap();
        }
        for (from, to) in &built.internal_links {
            let src = pipeline.by_name(&from.element_id).unwrap();
            let dst = pipeline.by_name(&to.element_id).unwrap();
            src.link_pads(from.pad_name.as_deref(), &dst, to.pad_name.as_deref())
                .expect("internal TAMS Output link");
        }
        let input = |name: &str| {
            built
                .elements
                .iter()
                .find(|(id, _)| *id == format!("{}:{}", instance_id, name))
                .map(|(_, e)| e.clone())
                .unwrap_or_else(|| panic!("no {}", name))
        };

        let video = gst::ElementFactory::make("videotestsrc")
            .property("num-buffers", frames)
            .build()
            .unwrap();
        let video_caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", 160)
                    .field("height", 90)
                    .field("framerate", gst::Fraction::new(25, 1))
                    .build(),
            )
            .build()
            .unwrap();
        let enc = x264_with_bframes();
        pipeline.add_many([&video, &video_caps, &enc]).unwrap();
        gst::Element::link_many([&video, &video_caps, &enc]).unwrap();
        enc.link(&input("video_input_0")).unwrap();

        // 1024 samples per buffer at 48 kHz; pinned, see #1579.
        let audio_buffers = (frames as i64 * 48_000 / 25 / 1024) as i32;
        let audio = gst::ElementFactory::make("audiotestsrc")
            .property("num-buffers", audio_buffers)
            .property("samplesperbuffer", 1024i32)
            .build()
            .unwrap();
        let rate = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("rate", 48_000i32)
                    .field("channels", 2i32)
                    .build(),
            )
            .build()
            .unwrap();
        let conv = gst::ElementFactory::make("audioconvert").build().unwrap();
        let resample = gst::ElementFactory::make("audioresample").build().unwrap();
        let aac = gst::ElementFactory::make("avenc_aac").build().unwrap();
        pipeline
            .add_many([&audio, &rate, &conv, &resample, &aac])
            .unwrap();
        gst::Element::link_many([&audio, &rate, &conv, &resample, &aac]).unwrap();
        aac.link(&input("audio_input_0")).unwrap();

        Self {
            pipeline,
            ctx,
            instance_id,
            gateway: gateway.to_string(),
            flow_id: uuid::Uuid::new_v4(),
        }
    }

    fn start(&self, runtime: &tokio::runtime::Runtime) {
        let _guard = runtime.enter();
        for setup in self.ctx.take_element_setups() {
            setup(self.flow_id, EventBroadcaster::with_capacity(16));
        }
        self.pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline plays");
    }

    /// Wait for EOS; the time it took, or `None` when `timeout` ran out.
    fn wait_for_eos(&self, timeout: Duration) -> Option<Duration> {
        let started = Instant::now();
        let bus = self.pipeline.bus().unwrap();
        while started.elapsed() < timeout {
            let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(50)) else {
                continue;
            };
            match msg.view() {
                gst::MessageView::Eos(_) => return Some(started.elapsed()),
                gst::MessageView::Error(e) => {
                    panic!("pipeline error: {} ({:?})", e.error(), e.debug())
                }
                _ => {}
            }
        }
        None
    }

    /// Run the stop drains and bring the pipeline down, as a flow stop does.
    fn stop(&self) {
        for drain in self.ctx.take_stop_drains() {
            drain();
        }
        self.teardown();
    }

    /// Bring the pipeline down with no stop drain taken, as a stop of a
    /// pipeline that is not PLAYING, or a drop of the pipeline manager, does
    /// (`take_stop_drains` returns none then).
    fn teardown(&self) {
        self.pipeline.set_state(gst::State::Null).unwrap();
        // Finalize as removing the flow's pipeline does: the appsink callbacks
        // hold the segmenter, whose sender keeps the uploader's channel open.
        // Without this the uploader never sees the channel close and never
        // flushes the last segment, which no next fragment closes.
        for element in self.pipeline.iterate_recurse().into_iter().flatten() {
            if let Ok(sink) = element.downcast::<gstreamer_app::AppSink>() {
                sink.set_callbacks(gstreamer_app::AppSinkCallbacks::builder().build());
            }
        }
    }

    /// The segments parked for the drainer so far, from the server's parking
    /// index: what the write gave up on, not what waits for its upload.
    fn parked(&self) -> Vec<std::path::PathBuf> {
        let dir = segment_dir(&self.gateway, &self.instance_id, "mux");
        strom::tams::park::parking()
            .page(&dir, None, 10_000)
            .into_iter()
            .map(|p| p.path)
            .collect()
    }
}

impl Drop for OfflineWrite {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(segment_dir(&self.gateway, &self.instance_id, "mux"));
    }
}

fn ready() -> bool {
    gst::init().unwrap();
    common::init_static_plugins();
    common::plugins_available(REQUIRED)
}

/// Wait until `registered` has held still for 1.5 s, or `timeout` is up.
fn wait_for_registrations(registered: &Registered, timeout: Duration) {
    let started = Instant::now();
    let mut last = (0usize, Instant::now());
    while started.elapsed() < timeout {
        let n = registered.lock().unwrap().len();
        if n != last.0 {
            last = (n, Instant::now());
        } else if n > 0 && last.1.elapsed() > Duration::from_millis(1500) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The registered timeranges of one TAMS flow, in order of start.
fn ranges_of(registered: &Registered, tams_flow: &str) -> Vec<(u64, u64)> {
    let mut r: Vec<(u64, u64)> = registered
        .lock()
        .unwrap()
        .iter()
        .filter(|(f, _)| f == tams_flow)
        .map(|(_, tr)| range_ns(tr))
        .collect();
    r.sort();
    r
}

/// Every TAMS flow id registered, once each.
fn tams_flows(registered: &Registered) -> Vec<String> {
    let mut f: Vec<String> = registered
        .lock()
        .unwrap()
        .iter()
        .map(|(f, _)| f.clone())
        .collect();
    f.sort();
    f.dedup();
    f
}

/// A 3 s file with audio and video, written offline with a given `start_tai`:
/// one continuous timerange as long as the file, starting at `start_tai` plus
/// the first running time (not at host TAI), and each segment's first video PTS
/// is its start (#1536). The same layout as a live write: one MPEG-TS flow with
/// video on PID 0x41 and audio on PID 0x42.
#[test]
fn offline_file_is_one_continuous_timerange_from_start_tai() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, registered, segments) = start_gateway(&runtime, Duration::ZERO);
    let start_tai_ns = 1_700_000_000u64 * 1_000_000_000;
    let write = OfflineWrite::new(&gateway, 500, 75, "1700000000:0");
    let wall = Instant::now();
    write.start(&runtime);
    let eos = write.wait_for_eos(Duration::from_secs(60));
    let eos = eos.expect("the pipeline reached EOS");
    write.stop();
    wait_for_registrations(&registered, Duration::from_secs(30));
    // AC6: whether the outer flow ran faster than real time.
    let _ = writeln!(
        std::io::stderr(),
        "offline write of a 3 s file: EOS after {} ms, all registered after {} ms",
        eos.as_millis(),
        wall.elapsed().as_millis()
    );

    let flows = tams_flows(&registered);
    assert_eq!(flows.len(), 1, "one muxed MPEG-TS flow: {:?}", flows);
    let ranges = ranges_of(&registered, &flows[0]);
    assert!(ranges.len() >= 5, "segments: {:?}", ranges);
    for pair in ranges.windows(2) {
        assert_eq!(pair[0].1, pair[1].0, "a gap or overlap: {:?}", ranges);
    }
    let (first, last) = (ranges[0].0, ranges[ranges.len() - 1].1);
    assert!(
        first >= start_tai_ns && first - start_tai_ns <= FRAME_NS,
        "starts at start_tai plus running time, not host TAI: {} ns after start_tai",
        first.wrapping_sub(start_tai_ns)
    );
    let length = last - first;
    let file = 3_000_000_000u64;
    assert!(
        length.abs_diff(file) <= FRAME_NS + AUDIO_FRAME_NS,
        "{} ns long for a {} ns file",
        length,
        file
    );

    let segments = segments.lock().unwrap().clone();
    assert_eq!(
        segments.len(),
        ranges.len(),
        "a segment's bytes are missing"
    );
    for (tr, bytes) in &segments {
        let (start, _) = range_ns(tr);
        let video = first_pts(bytes, VIDEO_PID).expect("video in every segment");
        let ticks = (start as u128 * 90_000 / 1_000_000_000) as u64 % (1 << 33);
        assert!(
            apart(video, ticks) <= 1_800 * 2,
            "{}: first video PTS {} against the start {}",
            tr,
            video,
            ticks
        );
    }
    assert!(
        segments.iter().any(|(_, b)| has_pid(b, AUDIO_PID)),
        "no audio on PID {:#x}",
        AUDIO_PID
    );
    runtime.shutdown_background();
}

/// Two offline writes at once, in two flows, with different start times: two
/// TAMS flows, each starting at its own `start_tai`.
#[test]
fn two_offline_flows_write_two_sources_and_do_not_mix() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, registered, _segments) = start_gateway(&runtime, Duration::ZERO);
    let a_start = 1_700_000_000u64 * 1_000_000_000;
    let b_start = 1_800_000_000u64 * 1_000_000_000;
    let a = OfflineWrite::new(&gateway, 500, 50, "1700000000:0");
    let b = OfflineWrite::new(&gateway, 500, 50, "1800000000:0");
    a.start(&runtime);
    b.start(&runtime);
    assert!(a.wait_for_eos(Duration::from_secs(60)).is_some());
    assert!(b.wait_for_eos(Duration::from_secs(60)).is_some());
    a.stop();
    b.stop();
    wait_for_registrations(&registered, Duration::from_secs(30));

    let flows = tams_flows(&registered);
    assert_eq!(flows.len(), 2, "two TAMS flows: {:?}", flows);
    let mut starts: Vec<u64> = flows
        .iter()
        .map(|f| {
            let ranges = ranges_of(&registered, f);
            for pair in ranges.windows(2) {
                assert_eq!(pair[0].1, pair[1].0, "gap in {}: {:?}", f, ranges);
            }
            ranges[0].0
        })
        .collect();
    starts.sort();
    assert!(starts[0].abs_diff(a_start) <= FRAME_NS, "{:?}", starts);
    assert!(starts[1].abs_diff(b_start) <= FRAME_NS, "{:?}", starts);
    runtime.shutdown_background();
}

/// A gateway that takes 500 ms per upload, against 200 ms segments: the
/// uploads cannot keep up. In offline mode the producer waits, so the
/// pipeline's EOS comes late (production was held back by the uploads) and
/// nothing is parked while the flow runs. Without the wait the 4 s file would
/// be produced in about a second and, with the 8-fragment offline channel
/// full, the finished fragments would be parked on disk.
///
/// "Parks nothing" is read before the stop: a fragment handed back by the
/// stop is parked by design, so the files on disk after it say nothing.
#[test]
fn a_slow_gateway_holds_the_producer_back_and_parks_nothing() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, registered, _segments) = start_gateway(&runtime, Duration::from_millis(500));
    let write = OfflineWrite::new(&gateway, 200, 100, "1700000000:0");
    write.start(&runtime);
    let eos = write
        .wait_for_eos(Duration::from_secs(120))
        .expect("the pipeline reached EOS");
    let parked = write.parked();
    let _ = writeln!(
        std::io::stderr(),
        "slow gateway: EOS after {} ms, {} parked before the stop",
        eos.as_millis(),
        parked.len()
    );
    assert!(
        parked.is_empty(),
        "segments parked while the flow ran: {:?}",
        parked
    );
    assert!(
        eos >= Duration::from_secs(3),
        "EOS after {:?}: the producer was not held back by the uploads",
        eos
    );
    write.stop();
    wait_for_registrations(&registered, Duration::from_secs(60));
    let flows = tams_flows(&registered);
    assert_eq!(flows.len(), 1);
    let ranges = ranges_of(&registered, &flows[0]);
    assert!(ranges.len() >= 15, "segments: {}", ranges.len());
    for pair in ranges.windows(2) {
        assert_eq!(pair[0].1, pair[1].0, "gap or overlap: {:?}", ranges);
    }
    runtime.shutdown_background();
}

/// A stop while the producer waits for room ends within the usual stop time.
#[test]
fn a_stop_while_the_producer_waits_does_not_hang() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, _registered, _segments) = start_gateway(&runtime, Duration::from_secs(2));
    // A long file, so that the producer is blocked when the stop comes.
    let write = OfflineWrite::new(&gateway, 200, 2_000, "1700000000:0");
    write.start(&runtime);
    std::thread::sleep(Duration::from_secs(5));
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || {
        write.stop();
        let _ = done_tx.send(());
    });
    // Stop drains wait up to 10 s in all, then the pipeline goes to NULL.
    let finished = done_rx.recv_timeout(Duration::from_secs(30)).is_ok();
    let _ = writeln!(
        std::io::stderr(),
        "stop took {} ms",
        started.elapsed().as_millis()
    );
    assert!(finished, "the stop hung while the producer waited for room");
    runtime.shutdown_background();
}

/// A teardown that takes no stop drain (the pipeline is set to NULL, or its
/// manager is dropped, while it is not PLAYING or has ended) ends the
/// producer's wait too. `basesink` holds its preroll lock while it renders,
/// so the change from PLAYING to PAUSED waits for the callback, which waits
/// for room: the wait has to see the change coming (ADR-003, ADR-009).
#[test]
fn a_teardown_with_no_stop_drain_ends_the_wait() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, _registered, _segments) = start_gateway(&runtime, Duration::from_secs(2));
    // A long file, so that the producer is blocked when the teardown comes.
    let write = OfflineWrite::new(&gateway, 200, 2_000, "1700000000:0");
    write.start(&runtime);
    std::thread::sleep(Duration::from_secs(5));
    let bus = write.pipeline.bus().unwrap();
    assert!(
        bus.pop_filtered(&[gst::MessageType::Eos]).is_none(),
        "the 80 s file ended: the producer was not blocked"
    );
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let started = Instant::now();
    std::thread::spawn(move || {
        write.teardown();
        let _ = done_tx.send(());
    });
    let finished = done_rx.recv_timeout(Duration::from_secs(15)).is_ok();
    let _ = writeln!(
        std::io::stderr(),
        "teardown without a drain took {} ms",
        started.elapsed().as_millis()
    );
    assert!(
        finished,
        "set_state(NULL) hung: the producer waits for room with no drain to end it"
    );
    runtime.shutdown_background();
}
