//! TAMS Output in offline mode (#1618): a file written into the store faster
//! than real time.
//!
//! - the segment times are `start_tai` plus running time, one continuous
//!   timerange as long as the file, whose segments carry the flow time in
//!   their MPEG-TS timestamps and are registered with its `ts_offset`
//!   (#1536), in the same multi-flow layout as a live write;
//! - with no start given, the timerange starts at host TAI;
//! - two flows at once write two sources and do not mix them;
//! - a gateway that answers slowly makes the producer wait: the pipeline's EOS
//!   comes late and nothing is parked on disk, while the flow runs or at a stop
//!   after the write has finished;
//! - a stop while the producer waits ends in time, with the stop drains and
//!   without them (a pipeline set to NULL or dropped, which takes no drain).
//!
//! The source is a non-live `videotestsrc` and `audiotestsrc` through the
//! encoders into the block, whose appsinks do not sync, so it runs as fast as
//! it is let, like a Media Player in Playlist mode with `sync=false`. That
//! Media Player bridge itself is not in these tests.
//!
//! The end of a write is reported once, as `TamsWriteFinished` (#1619):
//! complete after the last segment is registered, without a stop; failed, with
//! nothing parked, when the gateway refuses the registrations; never in live
//! mode, and not for a flow stopped before its end of stream. In MP4 it comes
//! after the last segment of every essence flow. With `retention_s`, retention
//! stops when the input ends.
//!
//! The gateway is a stub on a local port, as in `tams_output_test`.

use crate::common;
use crate::tams_output_test::ts_timeline::pes_per_pid;

use axum::extract::{Path, Query, State};
use axum::routing::{post, put};
use axum::{Json, Router};
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use strom::blocks::builtin::tams_output::{segment_dir, TamsOutputBuilder};
use strom::blocks::{BlockBuildContext, BlockBuilder};
use strom::events::EventBroadcaster;
use strom::tams::retention;
use strom::tams::tai_mapping::HostTai;
use strom_types::events::TamsWriteResult;
use strom_types::{PropertyValue, StromEvent};
use tokio::sync::broadcast::{error::TryRecvError, Receiver};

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
/// The 33-bit PTS counter.
const WRAP: u64 = 1 << 33;
/// One video frame at 25 fps, and one AAC frame at 48 kHz (and 1 ms for
/// rounding), in 90 kHz ticks.
const VIDEO_TICKS: u64 = 3_600;
const AUDIO_TICKS: u64 = 1_920 + 90;
/// An upload that is not answered within any test's bound. The TAMS client
/// gives a request up after 30 s, which would make room in the upload channel,
/// so the tests that use this finish before then.
const HUNG: Duration = Duration::from_secs(3600);

type Registered = Arc<Mutex<Vec<(String, String)>>>;
type Segments = Arc<Mutex<Vec<(String, axum::body::Bytes)>>>;
/// Each segment registration's `(timerange, ts_offset)`.
type TsOffsets = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// What else the stub keeps of what it was sent.
#[derive(Clone, Default)]
pub(crate) struct Recorded {
    /// Each flow registration body (`PUT /flows/{id}`), in order.
    flows: Arc<Mutex<Vec<serde_json::Value>>>,
    ts_offsets: TsOffsets,
    /// Each `DELETE /flows/{id}/segments` (retention), in order.
    deletes: Arc<Mutex<Vec<Delete>>>,
}

impl Recorded {
    /// The body of the last registration of flow `id`.
    pub(crate) fn flow(&self, id: &str) -> Option<serde_json::Value> {
        let flows = self.flows.lock().unwrap();
        flows.iter().rev().find(|body| body["id"] == id).cloned()
    }

    /// The `ts_offset` the segment at `timerange` was registered with.
    pub(crate) fn ts_offset(&self, timerange: &str) -> Option<String> {
        let offsets = self.ts_offsets.lock().unwrap();
        offsets
            .iter()
            .rev()
            .find(|(tr, _)| tr == timerange)?
            .1
            .clone()
    }
}

/// One segment deletion the stub was asked for.
#[derive(Clone, Debug)]
struct Delete {
    flow_id: String,
    timerange: String,
    /// How many segments were registered when it arrived.
    registered_before: usize,
}

#[derive(Clone)]
struct Stub {
    base: String,
    delay: Duration,
    /// Answer every segment registration with a server error.
    refuse: bool,
    registered: Registered,
    uploads: Arc<Mutex<HashMap<String, axum::body::Bytes>>>,
    segments: Segments,
    recorded: Recorded,
}

/// A stub gateway whose uploads take `delay` each. Returns its base URL.
pub(crate) fn start_gateway(
    runtime: &tokio::runtime::Runtime,
    delay: Duration,
) -> (String, Registered, Segments, Recorded) {
    start_gateway_with(runtime, delay, false)
}

/// [`start_gateway`]; with `refuse`, no segment registration is accepted.
fn start_gateway_with(
    runtime: &tokio::runtime::Runtime,
    delay: Duration,
    refuse: bool,
) -> (String, Registered, Segments, Recorded) {
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .expect("bind stub gateway");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let registered: Registered = Arc::default();
    let segments: Segments = Arc::default();
    let recorded = Recorded::default();
    let stub = Stub {
        base: base.clone(),
        delay,
        refuse,
        registered: registered.clone(),
        uploads: Arc::default(),
        segments: segments.clone(),
        recorded: recorded.clone(),
    };
    let app = Router::new()
        .route(
            "/flows/{id}",
            put(
                |State(s): State<Stub>, Json(body): Json<serde_json::Value>| async move {
                    s.recorded.flows.lock().unwrap().push(body);
                    axum::http::StatusCode::CREATED
                },
            ),
        )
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
                    if s.refuse {
                        return axum::http::StatusCode::INTERNAL_SERVER_ERROR;
                    }
                    let tr = body["timerange"].as_str().unwrap_or_default().to_string();
                    let obj = body["object_id"].as_str().unwrap_or_default();
                    if let Some(bytes) = s.uploads.lock().unwrap().remove(obj) {
                        s.segments.lock().unwrap().push((tr.clone(), bytes));
                    }
                    let off = body["ts_offset"].as_str().map(String::from);
                    s.recorded.ts_offsets.lock().unwrap().push((tr.clone(), off));
                    s.registered.lock().unwrap().push((id, tr));
                    axum::http::StatusCode::CREATED
                },
            )
            .delete(
                |State(s): State<Stub>,
                 Path(id): Path<String>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    let registered_before = s.registered.lock().unwrap().len();
                    s.recorded.deletes.lock().unwrap().push(Delete {
                        flow_id: id,
                        timerange: q.get("timerange").cloned().unwrap_or_default(),
                        registered_before,
                    });
                    axum::http::StatusCode::ACCEPTED
                },
            ),
        )
        .with_state(stub);
    runtime.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, registered, segments, recorded)
}

pub(crate) fn runtime() -> tokio::runtime::Runtime {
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

/// Distance between two 33-bit timestamps, the short way round.
fn apart(a: u64, b: u64) -> u64 {
    let d = a.wrapping_sub(b) % WRAP;
    d.min(WRAP - d)
}

/// H.264 with B-frames (the segmenter reorders by PTS, see the repo rule on
/// tests of timestamp code), GOP 25.
pub(crate) fn x264_with_bframes() -> gst::Element {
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
pub(crate) struct OfflineWrite {
    pub(crate) pipeline: gst::Pipeline,
    ctx: BlockBuildContext,
    pub(crate) instance_id: String,
    gateway: String,
    flow_id: uuid::Uuid,
    /// Where the block's events go. Subscribe before [`OfflineWrite::start`].
    pub(crate) events: EventBroadcaster,
}

/// What feeds the audio track of an [`OfflineWrite`].
#[derive(Clone, Copy, PartialEq)]
enum AudioFeed {
    /// No audio track.
    None,
    /// `audiotestsrc` for the length of the video.
    Tone,
    /// The track is there; the caller links `audio_input_0`.
    Caller,
}

impl OfflineWrite {
    /// `frames` video frames at 25 fps and the audio for the same length,
    /// into a TAMS Output with `segment_ms` segments, in offline mode with
    /// `start_tai` (a TAMS timestamp; empty = host TAI at the first buffer).
    fn new(gateway: &str, segment_ms: u64, frames: i32, start_tai: &str) -> Self {
        Self::build(
            gateway,
            segment_ms,
            frames,
            start_tai,
            true,
            "mpegts",
            AudioFeed::Tone,
            0,
        )
    }

    /// [`OfflineWrite::new`] with nothing linked to the audio track: the caller
    /// feeds `audio_input_0`.
    pub(crate) fn new_with_audio_input(
        gateway: &str,
        segment_ms: u64,
        frames: i32,
        start_tai: &str,
    ) -> Self {
        Self::build(
            gateway,
            segment_ms,
            frames,
            start_tai,
            true,
            "mpegts",
            AudioFeed::Caller,
            0,
        )
    }

    /// [`OfflineWrite::new`] with a rolling buffer of `retention_s` seconds.
    fn new_with_retention(
        gateway: &str,
        segment_ms: u64,
        frames: i32,
        start_tai: &str,
        retention_s: u64,
    ) -> Self {
        Self::build(
            gateway,
            segment_ms,
            frames,
            start_tai,
            true,
            "mpegts",
            AudioFeed::Tone,
            retention_s,
        )
    }

    /// [`OfflineWrite::new`] in MP4: one TAMS flow per essence. Without
    /// `audio` the block has the video track only.
    fn new_mp4(gateway: &str, segment_ms: u64, frames: i32, start_tai: &str, audio: bool) -> Self {
        let audio = if audio {
            AudioFeed::Tone
        } else {
            AudioFeed::None
        };
        Self::build(
            gateway, segment_ms, frames, start_tai, true, "mp4", audio, 0,
        )
    }

    /// The same pipeline with offline mode off and live sources.
    fn new_live(gateway: &str, segment_ms: u64, frames: i32) -> Self {
        Self::build(
            gateway,
            segment_ms,
            frames,
            "",
            false,
            "mpegts",
            AudioFeed::Tone,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        gateway: &str,
        segment_ms: u64,
        frames: i32,
        start_tai: &str,
        offline: bool,
        container: &str,
        audio_feed: AudioFeed,
        retention_s: u64,
    ) -> Self {
        let pipeline = gst::Pipeline::new();
        let instance_id = format!("tams_offline_{}", uuid::Uuid::new_v4().simple());
        let properties: HashMap<String, PropertyValue> = [
            ("gateway_url", PropertyValue::String(gateway.into())),
            ("segment_duration_ms", PropertyValue::UInt(segment_ms)),
            ("container", PropertyValue::String(container.into())),
            ("num_video_tracks", PropertyValue::UInt(1)),
            (
                "num_audio_tracks",
                PropertyValue::UInt(u64::from(audio_feed != AudioFeed::None)),
            ),
            ("offline", PropertyValue::Bool(offline)),
            ("offline_start_tai", PropertyValue::String(start_tai.into())),
            ("retention_s", PropertyValue::UInt(retention_s)),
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
            .property("is-live", !offline)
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

        if audio_feed == AudioFeed::Tone {
            // 1024 samples per buffer at 48 kHz; pinned, see #1579.
            let audio_buffers = (frames as i64 * 48_000 / 25 / 1024) as i32;
            let audio = gst::ElementFactory::make("audiotestsrc")
                .property("num-buffers", audio_buffers)
                .property("samplesperbuffer", 1024i32)
                .property("is-live", !offline)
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
        }

        Self {
            pipeline,
            ctx,
            instance_id,
            gateway: gateway.to_string(),
            flow_id: uuid::Uuid::new_v4(),
            events: EventBroadcaster::with_capacity(4096),
        }
    }

    pub(crate) fn start(&self, runtime: &tokio::runtime::Runtime) {
        let _guard = runtime.enter();
        for setup in self.ctx.take_element_setups() {
            setup(self.flow_id, self.events.clone());
        }
        self.pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline plays");
    }

    /// Wait for EOS; the time it took, or `None` when `timeout` ran out.
    pub(crate) fn wait_for_eos(&self, timeout: Duration) -> Option<Duration> {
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
    pub(crate) fn stop(&self) {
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

    /// The segment files on disk now: waiting for the upload, being written
    /// or parked.
    fn segment_files(&self) -> usize {
        let dir = segment_dir(&self.gateway, &self.instance_id, "mux");
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "ts"))
            .count()
    }

    /// The segments parked for the drainer so far, from the server's parking
    /// index: what the write gave up on, not what waits for its upload.
    pub(crate) fn parked(&self) -> Vec<std::path::PathBuf> {
        let segments = self.parked_segments();
        segments.into_iter().map(|p| p.path).collect()
    }

    /// [`Self::parked`], with each segment's times.
    fn parked_segments(&self) -> Vec<strom::tams::park::ParkedSegment> {
        let dir = segment_dir(&self.gateway, &self.instance_id, "mux");
        strom::tams::park::parking().page(&dir, None, 10_000)
    }
}

impl Drop for OfflineWrite {
    fn drop(&mut self) {
        for suffix in ["mux", "video", "audio-0"] {
            let dir = segment_dir(&self.gateway, &self.instance_id, suffix);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn ready() -> bool {
    gst::init().unwrap();
    common::init_static_plugins();
    common::plugins_available(REQUIRED)
}

/// Wait until `registered` has held still for 1.5 s, or `timeout` is up.
///
/// A pause of the uploader that long ends it early (#1707), so it is only for a
/// write that sends no `TamsWriteFinished`: a live one, or one stopped before
/// its end of stream. Any other waits with [`events_until_finished`].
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
/// and audio PTS are its start, with the `ts_offset` for them (#1536). The same
/// layout as a live write: one MPEG-TS `multi` flow with video on PID 0x41 and
/// audio on PID 0x42, collecting one member flow per track (#1361).
#[test]
fn offline_file_is_one_continuous_timerange_from_start_tai() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, registered, segments, recorded) = start_gateway(&runtime, Duration::ZERO);
    let start_tai_ns = 1_700_000_000u64 * 1_000_000_000;
    let write = OfflineWrite::new(&gateway, 500, 75, "1700000000:0");
    let wall = Instant::now();
    // Diagnostics for #1639: when the first encoded audio buffer leaves the
    // encoder for the block. A test-only probe that removes itself after it.
    let audio_arrival: Arc<OnceLock<Duration>> = Arc::default();
    let aac = write
        .pipeline
        .iterate_elements()
        .into_iter()
        .flatten()
        .find(|e| e.factory().is_some_and(|f| f.name() == "avenc_aac"))
        .expect("the AAC encoder");
    let arrived = audio_arrival.clone();
    aac.static_pad("src")
        .unwrap()
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let _ = arrived.set(wall.elapsed());
            gst::PadProbeReturn::Remove
        });
    let mut rx = write.events.subscribe();
    write.start(&runtime);
    let eos = write.wait_for_eos(Duration::from_secs(60));
    let eos = eos.expect("the pipeline reached EOS");
    let events = events_until_finished(&mut rx, 1, Duration::from_secs(30));
    let parked = write.parked();
    write.stop();
    // Diagnostics for #1639, before any assert so that a passing and a failing
    // run both show them: the first audio buffer, and each segment's PES
    // packets per PID, in the order they were registered.
    common::skip_notice(&format!(
        "tams offline: first audio buffer {:?} after the start",
        audio_arrival.get()
    ));
    for (i, (tr, bytes)) in segments.lock().unwrap().iter().enumerate() {
        common::skip_notice(&format!(
            "tams offline: segment {} {}: PES packets per PID (0x41 video, 0x42 audio) {:?}",
            i,
            tr,
            pes_per_pid(bytes)
        ));
    }
    // AC6: whether the outer flow ran faster than real time.
    let _ = writeln!(
        std::io::stderr(),
        "offline write of a 3 s file: EOS after {} ms, all registered after {} ms",
        eos.as_millis(),
        wall.elapsed().as_millis()
    );
    assert_complete(&events, &parked);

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
    let ts_offsets = recorded.ts_offsets.lock().unwrap().clone();
    for (tr, bytes) in &segments {
        let (start_ns, _) = range_ns(tr);
        let start = ticks(start_ns) % WRAP;
        let video = first_pts(bytes, VIDEO_PID).expect("video in every segment");
        assert!(
            apart(video, start) <= VIDEO_TICKS,
            "{}: first video PTS {} against the start {}",
            tr,
            video,
            start
        );
        let audio = first_pts(bytes, AUDIO_PID)
            .unwrap_or_else(|| panic!("{}: no audio on PID {:#x}", tr, AUDIO_PID));
        assert!(
            apart(audio, start) <= AUDIO_TICKS,
            "{}: first audio PTS {} against the start {}",
            tr,
            audio,
            start
        );

        let off = ts_offsets
            .iter()
            .find(|(t, _)| t == tr)
            .and_then(|(_, o)| o.as_deref())
            .unwrap_or_else(|| panic!("{} was registered without ts_offset", tr));
        let off_ns = strom_types::tams::parse_timestamp_signed(off).unwrap();
        // The last rollover at or before the start: a whole number of 2^33
        // ticks (to the nanosecond rounding), less than one rollover back.
        let back = start_ns as i64 - off_ns;
        assert!(
            (0..(WRAP as i64) * 100_000 / 9).contains(&back),
            "{}: ts_offset {} is not the last rollover before the start",
            tr,
            off
        );
        let rollovers = (off_ns as u128 * 90_000 + 500_000_000) / 1_000_000_000;
        assert_eq!(rollovers % WRAP as u128, 0, "{}: ts_offset {}", tr, off);
        // Object time plus ts_offset is where the segment starts.
        let placed = ticks(off_ns as u64) as i128 + video as i128;
        assert!(
            (placed - ticks(start_ns) as i128).abs() <= VIDEO_TICKS as i128,
            "{}: PTS {} plus ts_offset {} is not the start",
            tr,
            video,
            off
        );
    }

    assert_live_layout(
        &recorded.flows.lock().unwrap(),
        &write.instance_id,
        &flows[0],
    );
    runtime.shutdown_background();
}

/// 90 kHz ticks of a time in nanoseconds.
fn ticks(ns: u64) -> u64 {
    (ns as u128 * 90_000 / 1_000_000_000) as u64
}

/// The flows of a live MPEG-TS write of one video and one unlabelled audio
/// track (see `labelled_pairs_get_pids_languages_and_member_flows`): a `multi`
/// flow that holds the segments and collects a member flow per track, mapped
/// to its PID.
fn assert_live_layout(puts: &[serde_json::Value], instance_id: &str, segment_flow: &str) {
    let id = |suffix: &str| {
        uuid::Uuid::new_v5(
            &uuid::Uuid::from_u128(0x7a3f_2b10_5c84_4e6d_9f12_a8b7_c6d5_e4f3),
            format!("{}:{}", instance_id, suffix).as_bytes(),
        )
        .to_string()
    };
    let last_put = |flow: &str| {
        puts.iter()
            .rposition(|f| f["id"] == flow)
            .map(|i| (i, puts[i].clone()))
            .unwrap_or_else(|| panic!("flow {} never registered: {:#?}", flow, puts))
    };
    assert_eq!(
        segment_flow,
        id("mux"),
        "the segments are on the muxed flow"
    );
    let (mux_at, mux) = last_put(&id("mux"));
    assert_eq!(mux["format"], "urn:x-nmos:format:multi");

    let (video_at, video) = last_put(&id("mux-video"));
    assert!(video_at < mux_at, "video registered after the muxed flow");
    assert_eq!(video["format"], "urn:x-nmos:format:video");
    let (audio_at, audio) = last_put(&id("mux-audio-0"));
    assert!(audio_at < mux_at, "audio registered after the muxed flow");
    assert_eq!(audio["format"], "urn:x-nmos:format:audio");
    assert_eq!(audio["codec"], "audio/aac");
    assert!(audio.get("container").is_none(), "{}", audio);
    assert!(audio.get("container_mapping").is_none(), "{}", audio);

    assert_eq!(
        mux["flow_collection"],
        serde_json::json!([
            {
                "id": id("mux-video"),
                "role": "video",
                "container_mapping": {
                    "track_index": 0,
                    "format_track_index": 0,
                    "mp2ts_container": { "pid": VIDEO_PID }
                }
            },
            {
                "id": id("mux-audio-0"),
                "role": "audio-0",
                "container_mapping": {
                    "track_index": 1,
                    "format_track_index": 0,
                    "mp2ts_container": { "pid": AUDIO_PID },
                    "audio_track": { "channel_range": "0_1" }
                }
            }
        ])
    );
}

/// With no `offline_start_tai` (the default), the write is still one continuous
/// timerange, and it starts at host TAI as it was when the write began.
#[test]
fn offline_write_with_no_start_given_starts_at_host_tai() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, registered, _segments, _recorded) = start_gateway(&runtime, Duration::ZERO);
    let write = OfflineWrite::new(&gateway, 500, 75, "");
    let tai = HostTai::new();
    let before = tai.now_ns();
    let mut rx = write.events.subscribe();
    write.start(&runtime);
    assert!(write.wait_for_eos(Duration::from_secs(60)).is_some());
    let after = tai.now_ns();
    let events = events_until_finished(&mut rx, 1, Duration::from_secs(30));
    assert_complete(&events, &write.parked());
    write.stop();

    let flows = tams_flows(&registered);
    assert_eq!(flows.len(), 1, "one muxed MPEG-TS flow: {:?}", flows);
    let ranges = ranges_of(&registered, &flows[0]);
    assert!(ranges.len() >= 5, "segments: {:?}", ranges);
    for pair in ranges.windows(2) {
        assert_eq!(pair[0].1, pair[1].0, "a gap or overlap: {:?}", ranges);
    }
    let (first, last) = (ranges[0].0, ranges[ranges.len() - 1].1);
    assert!(
        first + FRAME_NS >= before && first <= after + FRAME_NS,
        "starts at {} ns, not at host TAI between {} and {}",
        first,
        before,
        after
    );
    assert!(
        (last - first).abs_diff(3_000_000_000) <= FRAME_NS + AUDIO_FRAME_NS,
        "{} ns long for a 3 s file",
        last - first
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
    let (gateway, registered, _segments, _recorded) = start_gateway(&runtime, Duration::ZERO);
    let a_start = 1_700_000_000u64 * 1_000_000_000;
    let b_start = 1_800_000_000u64 * 1_000_000_000;
    let a = OfflineWrite::new(&gateway, 500, 50, "1700000000:0");
    let b = OfflineWrite::new(&gateway, 500, 50, "1800000000:0");
    let mut a_rx = a.events.subscribe();
    let mut b_rx = b.events.subscribe();
    a.start(&runtime);
    b.start(&runtime);
    assert!(a.wait_for_eos(Duration::from_secs(60)).is_some());
    assert!(b.wait_for_eos(Duration::from_secs(60)).is_some());
    for (write, rx) in [(&a, &mut a_rx), (&b, &mut b_rx)] {
        let events = events_until_finished(rx, 1, Duration::from_secs(30));
        assert_complete(&events, &write.parked());
    }
    a.stop();
    b.stop();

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

/// A segment as `(start, length)` in ms, the start counted from
/// `1700000000:0`.
fn span_ms(start_ns: u64, end_ns: u64) -> (i64, u64) {
    let from = 1_700_000_000i64 * 1_000_000_000;
    let start = (start_ns as i64 - from) / 1_000_000;
    let length = (end_ns - start_ns) / 1_000_000;
    (start, length)
}

/// A gateway that takes 500 ms per upload, against 200 ms segments: the
/// uploads cannot keep up. In offline mode the producer waits, so the
/// pipeline's EOS comes late (production was held back by the uploads) and
/// nothing is parked. Without the wait the 4 s file would be produced in about
/// a second and, with the 8-fragment offline channel full, the finished
/// fragments would be parked on disk.
///
/// The stop comes after `TamsWriteFinished`: a fragment still on its way to
/// the uploader at a stop is parked by design. The producer's wait counts the
/// fragments queued on the segmenter's finisher too, so that EOS does not come
/// while many of them are still queued (#1641).
#[test]
fn a_slow_gateway_holds_the_producer_back_and_parks_nothing() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, registered, _segments, _recorded) =
        start_gateway(&runtime, Duration::from_millis(500));
    let write = OfflineWrite::new(&gateway, 200, 100, "1700000000:0");
    let mut rx = write.events.subscribe();
    let starting = Instant::now();
    write.start(&runtime);
    // Not part of `eos`, though the producer already runs during it.
    let start_call = starting.elapsed();
    let eos = write
        .wait_for_eos(Duration::from_secs(120))
        .expect("the pipeline reached EOS");
    // How far the producer is ahead of the uploads (#1641).
    let files_at_eos = write.segment_files();
    let registered_at_eos = registered.lock().unwrap().len();
    let _ = writeln!(
        std::io::stderr(),
        "slow gateway: EOS after {} ms, {} segments registered and {} segment files \
         on disk at EOS",
        eos.as_millis(),
        registered_at_eos,
        files_at_eos
    );
    let events = events_until_finished(&mut rx, 1, Duration::from_secs(60));
    let parked = write.parked();
    let _ = writeln!(
        std::io::stderr(),
        "slow gateway: {} parked before the stop",
        parked.len()
    );
    write.stop();
    let flows = tams_flows(&registered);
    let ranges = flows
        .first()
        .map(|f| ranges_of(&registered, f))
        .unwrap_or_default();
    // #1641: print what was registered and what was parked by now, before
    // anything is asserted. The count is of segments registered after the
    // stop, not of segments cut: a segment can be cut and not registered. The
    // starts show where one is missing, and the parked list whether the stop
    // parked it.
    let spans: Vec<(i64, u64)> = ranges.iter().map(|&(s, e)| span_ms(s, e)).collect();
    let _ = writeln!(
        std::io::stderr(),
        "slow gateway: start took {} ms, {} segments registered after the stop, \
         (start, length) in ms {:?}",
        start_call.as_millis(),
        spans.len(),
        spans
    );
    let parked_after: Vec<(i64, u64)> = write
        .parked_segments()
        .iter()
        .map(|p| span_ms(p.start_ns, p.end_ns))
        .collect();
    let _ = writeln!(
        std::io::stderr(),
        "slow gateway: {} parked after the stop, (start, length) in ms {:?}",
        parked_after.len(),
        parked_after
    );
    assert!(
        matches!(
            events.last(),
            Some(StromEvent::TamsWriteFinished {
                result: TamsWriteResult::Complete,
                ..
            })
        ),
        "the write did not end complete: {:?}",
        events.last()
    );
    assert!(
        parked.is_empty(),
        "segments parked while the flow ran: {:?}",
        parked
    );
    assert!(
        parked_after.is_empty(),
        "segments parked by the stop after the write finished: {:?}",
        parked_after
    );
    assert!(
        eos >= Duration::from_secs(3),
        "EOS after {:?}: the producer was not held back by the uploads",
        eos
    );
    assert_eq!(flows.len(), 1);
    assert!(ranges.len() >= 15, "segments: {}", ranges.len());
    for pair in ranges.windows(2) {
        assert_eq!(pair[0].1, pair[1].0, "gap or overlap: {:?}", ranges);
    }
    runtime.shutdown_background();
}

/// A stop while the producer waits for room ends within the usual stop time,
/// and the stop drain itself releases the producer: with no upload answered,
/// the pipeline reaches EOS after the drains, before any teardown.
#[test]
fn a_stop_while_the_producer_waits_does_not_hang() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, _registered, _segments, _recorded) = start_gateway(&runtime, HUNG);
    // A long file, so that the producer is blocked when the stop comes.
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
        for drain in write.ctx.take_stop_drains() {
            drain();
        }
        // The pipeline is still PLAYING, so only the drain's stop of the gate
        // can end the wait; the rest of the file is then discarded.
        let released = write.wait_for_eos(Duration::from_secs(15)).is_some();
        write.teardown();
        let _ = done_tx.send(released);
    });
    let released = done_rx.recv_timeout(Duration::from_secs(22));
    let _ = writeln!(
        std::io::stderr(),
        "stop took {} ms",
        started.elapsed().as_millis()
    );
    assert_eq!(
        released,
        Ok(true),
        "the stop hung, or left the producer waiting for room"
    );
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
    let (gateway, _registered, _segments, _recorded) = start_gateway(&runtime, HUNG);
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

/// Events until `count` `TamsWriteFinished` have come, or `timeout` is up.
pub(crate) fn events_until_finished(
    rx: &mut Receiver<StromEvent>,
    count: usize,
    timeout: Duration,
) -> Vec<StromEvent> {
    let started = Instant::now();
    let mut seen = Vec::new();
    let mut finished = 0;
    while finished < count && started.elapsed() < timeout {
        match rx.try_recv() {
            Ok(event) => {
                finished += usize::from(matches!(event, StromEvent::TamsWriteFinished { .. }));
                seen.push(event);
            }
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("event channel: {:?}", e),
        }
    }
    assert_eq!(
        finished, count,
        "TamsWriteFinished events within {:?}",
        timeout
    );
    seen
}

/// The events of [`events_until_finished`] end in a complete write, and it has
/// parked nothing.
pub(crate) fn assert_complete(events: &[StromEvent], parked: &[std::path::PathBuf]) {
    assert!(
        matches!(
            events.last(),
            Some(StromEvent::TamsWriteFinished {
                result: TamsWriteResult::Complete,
                ..
            })
        ),
        "the write did not end complete: {:?}",
        events.last()
    );
    assert!(parked.is_empty(), "segments parked: {:?}", parked);
}

/// Everything already sent.
fn events_so_far(rx: &mut Receiver<StromEvent>) -> Vec<StromEvent> {
    let mut seen = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(event) => seen.push(event),
            Err(TryRecvError::Empty) => return seen,
            Err(e) => panic!("event channel: {:?}", e),
        }
    }
}

fn finished_count(events: &[StromEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, StromEvent::TamsWriteFinished { .. }))
        .count()
}

/// The TAMS id a block derives for `suffix`.
fn derived_id(instance_id: &str, suffix: &str) -> String {
    uuid::Uuid::new_v5(
        &uuid::Uuid::from_u128(0x7a3f_2b10_5c84_4e6d_9f12_a8b7_c6d5_e4f3),
        format!("{}:{}", instance_id, suffix).as_bytes(),
    )
    .to_string()
}

/// A write that reaches EOS reports complete once, with no stop: after the last
/// registered segment, with the timerange of all of them.
#[test]
fn an_offline_write_reports_complete_after_its_last_segment() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, registered, _segments, _recorded) = start_gateway(&runtime, Duration::ZERO);
    let write = OfflineWrite::new(&gateway, 500, 75, "1700000000:0");
    let mut rx = write.events.subscribe();
    write.start(&runtime);
    assert!(write.wait_for_eos(Duration::from_secs(60)).is_some());
    // Before any stop: the pipeline is still PLAYING.
    let events = events_until_finished(&mut rx, 1, Duration::from_secs(30));

    let Some(StromEvent::TamsWriteFinished {
        flow_id,
        block_id,
        tams_source_id,
        tams_flow_id,
        timerange,
        result,
        reason,
    }) = events.last()
    else {
        panic!("the last event is not the end of the write: {:?}", events);
    };
    assert_eq!(*result, TamsWriteResult::Complete, "{:?}", reason);
    assert_eq!(*reason, None);
    assert_eq!(*flow_id, write.flow_id);
    assert_eq!(*block_id, write.instance_id);
    assert_eq!(*tams_flow_id, derived_id(&write.instance_id, "mux"));
    assert_eq!(*tams_source_id, derived_id(&write.instance_id, "source"));

    let ranges = ranges_of(&registered, tams_flow_id);
    let announced = events
        .iter()
        .filter(|e| matches!(e, StromEvent::TamsSegmentRegistered { .. }))
        .count();
    assert!(ranges.len() >= 5, "segments: {:?}", ranges);
    assert_eq!(announced, ranges.len(), "a segment came after the end");
    let union = (ranges[0].0, ranges[ranges.len() - 1].1);
    let timerange = timerange.as_deref().expect("a timerange");
    assert_eq!(range_ns(timerange), union);

    write.stop();
    std::thread::sleep(Duration::from_millis(500));
    let later = events_so_far(&mut rx);
    assert_eq!(finished_count(&later), 0, "a second event: {:?}", later);
    assert_eq!(
        later
            .iter()
            .filter(|e| matches!(e, StromEvent::TamsSegmentRegistered { .. }))
            .count(),
        0
    );
    runtime.shutdown_background();
}

/// With `retention_s`, an offline write is trimmed while it runs and no longer
/// once its input has ended, although the pipeline stays PLAYING (#1619). The
/// media is from 2023, far outside the window, so a retention task that lived
/// as long as the pipeline would go on deleting it after `complete`.
#[test]
fn an_offline_write_with_retention_stops_deleting_when_its_input_ends() {
    if !ready() {
        return;
    }
    const RETENTION_S: u64 = 30;
    // The wait between two deletion rounds: 5 s for this window.
    let round = retention::interval(Duration::from_secs(RETENTION_S));
    let runtime = runtime();
    // Slow uploads keep the write going well past the first round, which is
    // sent as soon as the pipeline starts.
    let (gateway, registered, _segments, recorded) =
        start_gateway(&runtime, Duration::from_millis(200));
    let write = OfflineWrite::new_with_retention(&gateway, 500, 75, "1700000000:0", RETENTION_S);
    let mut rx = write.events.subscribe();

    // Stage 1: the write runs to its end.
    write.start(&runtime);
    assert!(
        write.wait_for_eos(Duration::from_secs(60)).is_some(),
        "stage 1: no EOS within 60 s"
    );
    let events = events_until_finished(&mut rx, 1, Duration::from_secs(30));
    assert!(
        matches!(
            events.last(),
            Some(StromEvent::TamsWriteFinished {
                result: TamsWriteResult::Complete,
                ..
            })
        ),
        "stage 1: the write did not complete: {:?}",
        events.last()
    );

    // Stage 2: retention was active during the write, on this flow, and what
    // it asked to delete covers everything that was written.
    let mux = derived_id(&write.instance_id, "mux");
    let ranges = ranges_of(&registered, &mux);
    let during = recorded.deletes.lock().unwrap().clone();
    let first = during
        .first()
        .expect("stage 2: retention sent no DELETE before complete");
    assert_eq!(first.flow_id, mux, "stage 2: {:?}", first);
    assert!(
        first.registered_before < ranges.len(),
        "stage 2: the first DELETE came after the last segment: {:?}",
        first
    );
    let cutoff = first
        .timerange
        .strip_prefix('_')
        .and_then(|t| t.strip_suffix(')'))
        .map(ts_ns)
        .expect("stage 2: an open-start timerange");
    let written_end = ranges.last().expect("stage 2: no segments").1;
    assert!(
        cutoff > written_end,
        "stage 2: the written media is inside the window: {:?}",
        first
    );

    // Stage 3: PLAYING for two more rounds, with no DELETE. A round that began
    // just before the input ended gets 1 s to arrive first.
    std::thread::sleep(Duration::from_secs(1));
    let at_complete = recorded.deletes.lock().unwrap().len();
    std::thread::sleep(round * 2 + Duration::from_secs(1));
    assert_eq!(
        write.pipeline.current_state(),
        gst::State::Playing,
        "stage 3: the pipeline is not PLAYING"
    );
    let all = recorded.deletes.lock().unwrap().clone();
    assert_eq!(
        all.len(),
        at_complete,
        "stage 3: retention went on after the input ended: {:?}",
        &all[at_complete..]
    );

    write.stop();
    runtime.shutdown_background();
}

/// A gateway that refuses every registration: one failed event with a reason,
/// nothing parked, no segment file left, and the input still runs to its end.
#[test]
fn a_refusing_gateway_fails_the_offline_write_and_parks_nothing() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, _registered, _segments, _recorded) =
        start_gateway_with(&runtime, Duration::ZERO, true);
    let write = OfflineWrite::new(&gateway, 500, 250, "1700000000:0");
    let mut rx = write.events.subscribe();
    write.start(&runtime);
    let mut events = events_until_finished(&mut rx, 1, Duration::from_secs(60));
    assert!(
        write.wait_for_eos(Duration::from_secs(60)).is_some(),
        "the failed write held the input back"
    );
    let parked = write.parked();
    assert!(parked.is_empty(), "parked: {:?}", parked);
    write.stop();

    let dir = segment_dir(&write.gateway, &write.instance_id, "mux");
    let left = || -> Vec<String> {
        std::fs::read_dir(&dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with("seg_"))
                    .collect()
            })
            .unwrap_or_default()
    };
    let started = Instant::now();
    while !left().is_empty() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(left().is_empty(), "segment files left: {:?}", left());
    assert!(write.parked().is_empty());

    events.extend(events_so_far(&mut rx));
    assert_eq!(finished_count(&events), 1, "{:?}", events);
    let finished = events
        .iter()
        .find(|e| matches!(e, StromEvent::TamsWriteFinished { .. }));
    let Some(StromEvent::TamsWriteFinished {
        result,
        reason,
        timerange,
        ..
    }) = finished
    else {
        panic!("no end of write: {:?}", events);
    };
    assert_eq!(*result, TamsWriteResult::Failed);
    assert_eq!(*timerange, None);
    let reason = reason.as_deref().expect("a reason");
    assert!(
        reason.starts_with("a segment could not be uploaded") && reason.contains("500"),
        "{}",
        reason
    );
    runtime.shutdown_background();
}

/// Two offline writes at once into one event channel: each event carries its
/// own flow and block.
#[test]
fn two_offline_writes_each_report_their_own_flow_and_block() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, _registered, _segments, _recorded) = start_gateway(&runtime, Duration::ZERO);
    let a = OfflineWrite::new(&gateway, 500, 50, "1700000000:0");
    let mut b = OfflineWrite::new(&gateway, 500, 50, "1800000000:0");
    b.events = a.events.clone();
    let mut rx = a.events.subscribe();
    a.start(&runtime);
    b.start(&runtime);
    assert!(a.wait_for_eos(Duration::from_secs(60)).is_some());
    assert!(b.wait_for_eos(Duration::from_secs(60)).is_some());
    let events = events_until_finished(&mut rx, 2, Duration::from_secs(30));

    let mut got: Vec<(uuid::Uuid, String, String, TamsWriteResult)> = events
        .iter()
        .filter_map(|e| match e {
            StromEvent::TamsWriteFinished {
                flow_id,
                block_id,
                tams_flow_id,
                result,
                ..
            } => Some((*flow_id, block_id.clone(), tams_flow_id.clone(), *result)),
            _ => None,
        })
        .collect();
    got.sort_by_key(|g| g.0);
    let mut want: Vec<_> = [&a, &b]
        .iter()
        .map(|w| {
            (
                w.flow_id,
                w.instance_id.clone(),
                derived_id(&w.instance_id, "mux"),
                TamsWriteResult::Complete,
            )
        })
        .collect();
    want.sort_by_key(|w| w.0);
    assert_eq!(got, want);
    a.stop();
    b.stop();
    runtime.shutdown_background();
}

/// Live mode reports no end of write, at EOS or after the stop.
#[test]
fn a_live_write_sends_no_write_finished_event() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, registered, _segments, _recorded) = start_gateway(&runtime, Duration::ZERO);
    let write = OfflineWrite::new_live(&gateway, 500, 50);
    let mut rx = write.events.subscribe();
    write.start(&runtime);
    assert!(write.wait_for_eos(Duration::from_secs(60)).is_some());
    write.stop();
    wait_for_registrations(&registered, Duration::from_secs(30));
    let events = events_so_far(&mut rx);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, StromEvent::TamsSegmentRegistered { .. })),
        "nothing was written: {:?}",
        events
    );
    assert_eq!(finished_count(&events), 0, "{:?}", events);
    runtime.shutdown_background();
}

/// MP4 writes one TAMS flow per essence: one complete event, after the last
/// segment of all of them, with the timerange of all of them. Its ids are those
/// of the multi flow, or of the only essence flow of a block with one track.
#[test]
fn an_offline_mp4_write_reports_complete_once_after_every_essence() {
    if !ready() || !common::plugins_available(&["mp4mux"]) {
        return;
    }
    let runtime = runtime();
    for audio in [true, false] {
        let (gateway, registered, _segments, _recorded) = start_gateway(&runtime, Duration::ZERO);
        let write = OfflineWrite::new_mp4(&gateway, 500, 75, "1700000000:0", audio);
        let mut rx = write.events.subscribe();
        write.start(&runtime);
        assert!(write.wait_for_eos(Duration::from_secs(60)).is_some());
        let events = events_until_finished(&mut rx, 1, Duration::from_secs(30));

        let Some(StromEvent::TamsWriteFinished {
            tams_source_id,
            tams_flow_id,
            timerange,
            result,
            reason,
            ..
        }) = events.last()
        else {
            panic!("the last event is not the end of the write: {:?}", events);
        };
        assert_eq!(*result, TamsWriteResult::Complete, "{:?}", reason);
        let id = |suffix: &str| derived_id(&write.instance_id, suffix);
        let (flow, source, mut essence_flows) = if audio {
            (id("mux"), id("source"), vec![id("video"), id("audio-0")])
        } else {
            (id("video"), id("video-source"), vec![id("video")])
        };
        assert_eq!(*tams_flow_id, flow);
        assert_eq!(*tams_source_id, source);

        essence_flows.sort();
        assert_eq!(tams_flows(&registered), essence_flows);
        let mut ranges = Vec::new();
        for essence in &essence_flows {
            let of_flow = ranges_of(&registered, essence);
            assert!(of_flow.len() >= 5, "{}: {:?}", essence, of_flow);
            ranges.extend(of_flow);
        }
        let announced = events
            .iter()
            .filter(|e| matches!(e, StromEvent::TamsSegmentRegistered { .. }))
            .count();
        assert_eq!(announced, ranges.len(), "a segment came after the end");
        let start = ranges.iter().map(|r| r.0).min().unwrap();
        let end = ranges.iter().map(|r| r.1).max().unwrap();
        let timerange = timerange.as_deref().expect("a timerange");
        assert_eq!(range_ns(timerange), (start, end));

        write.stop();
        std::thread::sleep(Duration::from_millis(500));
        let later = events_so_far(&mut rx);
        assert_eq!(finished_count(&later), 0, "a second event: {:?}", later);
        assert_eq!(registered.lock().unwrap().len(), ranges.len());
    }
    runtime.shutdown_background();
}

/// A flow stopped in the middle of an offline write, with every upload going
/// through, reports neither complete nor failed.
#[test]
fn a_stop_in_the_middle_of_an_offline_write_sends_no_write_finished_event() {
    if !ready() {
        return;
    }
    let runtime = runtime();
    let (gateway, registered, _segments, _recorded) =
        start_gateway(&runtime, Duration::from_millis(100));
    // 80 s of input: the uploads, at 100 ms each, hold the producer far from
    // its end.
    let write = OfflineWrite::new(&gateway, 200, 2_000, "1700000000:0");
    let mut rx = write.events.subscribe();
    write.start(&runtime);
    let started = Instant::now();
    while registered.lock().unwrap().is_empty() && started.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !registered.lock().unwrap().is_empty(),
        "nothing was written"
    );
    let bus = write.pipeline.bus().unwrap();
    assert!(
        bus.pop_filtered(&[gst::MessageType::Eos]).is_none(),
        "the input ended before the stop"
    );
    write.stop();
    wait_for_registrations(&registered, Duration::from_secs(60));
    let events = events_so_far(&mut rx);
    assert_eq!(finished_count(&events), 0, "{:?}", events);
    runtime.shutdown_background();
}
