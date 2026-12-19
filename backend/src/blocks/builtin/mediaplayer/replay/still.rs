//! A still of one frame of a TAMS source, for `GET
//! /api/flows/{id}/replay-still/{source_id}` (ADR-024).
//!
//! The request names a running replay flow, a TAMS source and a time on the
//! group's axis. From the flow it takes the gateway and its credentials (the
//! properties of a timeline player on a TAMS source) and the source's time
//! offset (`source_offsets_ms`, else the player's own `offset_ms`). It lists
//! the one segment that covers the time, downloads it into memory, decodes it
//! on the CPU in a temporary pipeline of the replay decode code
//! ([`decode_bytes`]), picks the frame the player would show at that time
//! (the latest one at or before it, on the segment's frame grid, as
//! [`map_to_grid`] places them), scales it to [`REPLAY_STILL_WIDTH`] and
//! encodes a JPEG in a second small pipeline.
//!
//! The decode is not a flow and not a replay player: it has no id, is not
//! saved, is in no group and keeps nothing. Both pipelines are set to `Null`
//! on every path. One still is made at a time on the server ([`StillLimit`]);
//! another request is refused with [`StillError::Busy`], not queued.
//!
//! The decode is on the CPU with system memory: [`cpu_decoder`] never picks a
//! hardware decoder (not the player's `pick_decoder`), and `decode_bytes`
//! converts to NV12 in system memory. Its streaming threads are not a flow
//! block's, so they are [`PipelineThreads::Outside`] (normal scheduling, not
//! filed under a block in the thread registry).

use super::decode::{
    caps_frame_rate, decode_bytes, decode_timeout, map_to_grid, DecodeError, PipelineThreads,
};
use super::grid::FrameGrid;
use super::source::tams::TamsIndex;
use super::source::{is_gone, Segment, SourceIndex, SourceSpec};
use super::source_offsets;
use crate::tams::auth::TamsAuth;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use strom_types::mediaplayer::{PlayerMode, MEDIA_PLAYER_BLOCK_ID, SOURCE_PROPERTY};
use strom_types::replay::{ReplayStillQuery, REPLAY_STILL_WIDTH};
use strom_types::{Flow, FlowId, PropertyValue};
use tracing::{debug, warn};

const MS: i64 = 1_000_000;

/// How long the JPEG encode may take.
const ENCODE_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(10);

/// A finished still.
#[derive(Debug)]
pub struct Still {
    pub jpeg: Vec<u8>,
    /// TAI of the frame that was picked (source time, without the offset).
    pub frame_tai_ns: i64,
}

/// Why a still could not be made. Each has its own code and message.
#[derive(Debug, PartialEq, Eq)]
pub enum StillError {
    /// The time is missing, given twice, or not a time.
    Invalid(String),
    /// The flow has no replay player on a TAMS source: no access to read.
    NoTamsSource,
    /// Another still is being made.
    Busy,
    /// The store has no such TAMS flow.
    UnknownSource,
    /// The store covers the time, but no segment does (a hole).
    Gap,
    /// The time is before the first or after the last segment.
    OutOfRange,
    /// The store lists the segment but no longer has its object.
    Gone,
    /// The store could not be read.
    Store,
    /// The source is not H.264 in MPEG-TS or MP4, or this build has no CPU
    /// H.264 decoder.
    Unsupported(String),
    /// The segment did not decode, or the picture did not encode.
    Decode(String),
}

impl StillError {
    /// The error code, as `error` in the response.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "invalid",
            Self::NoTamsSource => "no_tams_source",
            Self::Busy => "busy",
            Self::UnknownSource => "unknown_source",
            Self::Gap => "gap",
            Self::OutOfRange => "out_of_range",
            Self::Gone => "gone",
            Self::Store => "store_error",
            Self::Unsupported(_) => "unsupported",
            Self::Decode(_) => "decode_failed",
        }
    }
}

impl std::fmt::Display for StillError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::Unsupported(m) | Self::Decode(m) => f.write_str(m),
            Self::NoTamsSource => f.write_str(
                "the flow has no replay player (Media Player, mode timeline) on a TAMS source",
            ),
            Self::Busy => f.write_str("another still is being made, try again shortly"),
            Self::UnknownSource => f.write_str("the TAMS store has no such source"),
            Self::Gap => f.write_str("the source has no segment at that time (a gap)"),
            Self::OutOfRange => f.write_str("that time is outside the media the store has"),
            Self::Gone => f.write_str("the segment is no longer in the store"),
            Self::Store => f.write_str("the TAMS store could not be read"),
        }
    }
}

impl std::error::Error for StillError {}

/// The one-at-a-time limit. A request that finds it taken is refused.
#[derive(Default)]
pub struct StillLimit(AtomicBool);

impl StillLimit {
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    /// The slot, if no other still holds it. Released when dropped.
    fn take(&self) -> Option<StillSlot<'_>> {
        self.0
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| StillSlot(&self.0))
    }
}

/// The server's limit: one still at a time, whatever the flow. Server-wide on
/// purpose (it bounds the host's CPU and memory), so not keyed on a block.
pub static LIMIT: StillLimit = StillLimit::new();

struct StillSlot<'a>(&'a AtomicBool);

impl Drop for StillSlot<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The time asked for, on the group's axis (ns).
pub fn group_time(query: &ReplayStillQuery) -> Result<i64, StillError> {
    let invalid = |m: String| Err(StillError::Invalid(m));
    match (query.t.as_deref(), query.utc.as_deref()) {
        (Some(t), None) => match t.trim().parse::<i64>() {
            Ok(ns) => Ok(ns),
            Err(_) => invalid(format!("bad t '{}', want integer nanoseconds", t)),
        },
        (None, Some(utc)) => match strom_types::tai::parse_utc(utc.trim()) {
            Some(utc_ns) => Ok(strom_types::tai::utc_to_tai_ns(utc_ns)),
            None => invalid(format!("bad utc '{}', want RFC 3339", utc)),
        },
        _ => invalid("give exactly one of t (group time, ns) and utc (RFC 3339)".to_string()),
    }
}

/// The source's own time for a group time: the group's axis is the source's
/// TAI plus the source's offset.
pub fn source_time(group_t: i64, offset_ns: i64) -> i64 {
    group_t.saturating_sub(offset_ns)
}

/// Where a source is read from, and its offset on the group's axis.
pub struct Access {
    pub index: Arc<dyn SourceIndex>,
    pub offset_ns: i64,
}

/// The access to `source_id` from the replay players of `flow`: the gateway
/// and credentials of a timeline player on a TAMS source (the player that
/// shows `source_id` if there is one, else the first), and the offset the
/// flow gives the source (`source_offsets_ms`, else that player's own
/// `offset_ms`, else none). A source the flow does not list is taken from
/// the same store as the first player.
pub fn access(flow_id: FlowId, flow: &Flow, source_id: &str) -> Result<Access, StillError> {
    // A TAMS flow id is a UUID. It becomes a path in the store's URL, so
    // nothing else goes there.
    if uuid::Uuid::parse_str(source_id).is_err() {
        return Err(StillError::Invalid(format!(
            "bad source '{}', want a TAMS flow id (UUID)",
            source_id
        )));
    }
    let mut players = Vec::new();
    for b in &flow.blocks {
        if b.block_definition_id != MEDIA_PLAYER_BLOCK_ID
            || !matches!(
                PlayerMode::from_properties(&b.properties),
                Ok(PlayerMode::Timeline)
            )
        {
            continue;
        }
        let Some(PropertyValue::String(uri)) = b.properties.get(SOURCE_PROPERTY) else {
            continue;
        };
        if let Ok(SourceSpec::Tams {
            gateway,
            flow_id: shown,
        }) = super::source::parse_source(uri, "")
        {
            let shown = shown
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .to_string();
            players.push((b, uri.as_str(), gateway, shown));
        }
    }
    let (block, uri, gateway, shown) = players
        .iter()
        .find(|p| p.3 == source_id)
        .or_else(|| players.first())
        .ok_or(StillError::NoTamsSource)?;

    let spec = SourceSpec::Tams {
        gateway: gateway.clone(),
        flow_id: source_id.to_string(),
    };
    let ident = super::source_ident(&spec, "");
    let listed = [ident.source.as_deref(), ident.source_id.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|k| {
            flow.properties
                .source_offsets_ms
                .get(k)
                .copied()
                .filter(|ms| source_offsets::check(k, *ms).is_ok())
        });
    let offset_ns = match listed {
        Some(ms) => ms * MS,
        // The player's own `offset_ms` belongs to the source it shows.
        None if shown == source_id => {
            let own = SourceSpec::Tams {
                gateway: gateway.clone(),
                flow_id: shown.clone(),
            };
            super::player_config(&block.properties, uri, &own)
                .map(|c| c.offset_ns)
                .unwrap_or(0)
        }
        None => 0,
    };
    let auth = TamsAuth::from_properties(&block.properties, gateway)
        .map_err(StillError::Invalid)?
        .method(&flow_id.to_string());
    let index = TamsIndex::new(gateway, source_id, auth).map_err(|e| {
        warn!("Replay still: cannot open the store: {:#}", e);
        StillError::Store
    })?;
    Ok(Access {
        index: Arc::new(index),
        offset_ns,
    })
}

/// A still of the frame of `index` at `tai_ns` (the source's own time).
/// Takes the server's slot first; it is held until the decode is done, even
/// if the caller gives up.
pub async fn make_still(
    limit: &'static StillLimit,
    index: Arc<dyn SourceIndex>,
    tai_ns: i64,
) -> Result<Still, StillError> {
    let slot = limit.take().ok_or(StillError::Busy)?;
    let info = index.info().await.map_err(|e| {
        if is_gone(&e) {
            StillError::UnknownSource
        } else {
            warn!("Replay still: reading the source failed: {:#}", e);
            StillError::Store
        }
    })?;
    let seg = find_segment(index.as_ref(), tai_ns).await?;
    let bytes = index.fetch(&seg).await.map_err(|e| {
        if is_gone(&e) {
            StillError::Gone
        } else {
            warn!(
                "Replay still: fetching segment {} failed: {:#}",
                seg.object_id, e
            );
            StillError::Store
        }
    })?;
    // The decode runs on a blocking thread that owns the slot: a caller that
    // goes away does not free it while the decode still runs.
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        decode_still(
            bytes,
            &seg,
            info.container.as_deref(),
            info.frame_rate,
            tai_ns,
        )
    })
    .await
    .map_err(|e| StillError::Decode(format!("the decode task failed: {}", e)))?
}

/// The segment that covers `tai_ns`, or why there is none.
async fn find_segment(index: &dyn SourceIndex, tai_ns: i64) -> Result<Segment, StillError> {
    let store = |e: anyhow::Error| {
        warn!("Replay still: listing segments failed: {:#}", e);
        StillError::Store
    };
    let listed = index
        .list(tai_ns, tai_ns.saturating_add(1))
        .await
        .map_err(store)?;
    if let Some(seg) = listed
        .into_iter()
        .find(|s| s.start_ns <= tai_ns && tai_ns < s.end_ns)
    {
        return Ok(seg);
    }
    // None covers it: a hole inside the store's media, or outside it.
    let first = index.first().await.map_err(store)?;
    let last = index.last().await.map_err(store)?;
    match (first, last) {
        (Some(f), Some(l)) if f.start_ns <= tai_ns && tai_ns < l.end_ns => Err(StillError::Gap),
        _ => Err(StillError::OutOfRange),
    }
}

/// The H.264 decoder that runs on the CPU, never a hardware one.
fn cpu_decoder() -> Result<&'static str, StillError> {
    ["avdec_h264", "openh264dec"]
        .into_iter()
        .find(|name| gst::ElementFactory::find(name).is_some())
        .ok_or_else(|| {
            StillError::Unsupported(
                "this build has no CPU H.264 decoder (avdec_h264 or openh264dec)".to_string(),
            )
        })
}

/// Decode `bytes`, the object of `seg`, and encode the frame at `tai_ns` as a
/// JPEG. Blocking. `frame_rate` is the source's, else the stream's.
pub fn decode_still(
    bytes: Vec<u8>,
    seg: &Segment,
    container: Option<&str>,
    frame_rate: Option<(u32, u32)>,
    tai_ns: i64,
) -> Result<Still, StillError> {
    gst::init().map_err(|e| StillError::Decode(e.to_string()))?;
    let decoder = cpu_decoder()?;
    let started = std::time::Instant::now();
    let decoded = decode_bytes(
        Arc::new(bytes),
        container,
        decoder,
        decode_timeout(seg.duration_ns()),
        &PipelineThreads::Outside,
    )
    .map_err(|e| match e {
        DecodeError::Unsupported(m) => StillError::Unsupported(m),
        DecodeError::Failed(m) => StillError::Decode(m),
    })?;
    let (n, d) = frame_rate
        .or_else(|| caps_frame_rate(&decoded.caps))
        .ok_or_else(|| StillError::Decode("the source has no frame rate".to_string()))?;
    let grid = FrameGrid::new(n, d, seg.first_sample_tai())
        .ok_or_else(|| StillError::Decode("the source has no frame rate".to_string()))?;
    let caps = decoded.caps.clone();
    let n_decoded = decoded.frames.len();
    let frames = map_to_grid(seg, &grid, decoded.frames, decoded.first_pts);
    let (frame_tai_ns, frame) = frame_at(frames, tai_ns).ok_or_else(|| {
        StillError::Decode(format!(
            "none of {} decoded frames fall inside the segment's timerange",
            n_decoded
        ))
    })?;
    let jpeg = encode_jpeg(&frame, &caps)?;
    debug!(
        "Replay still: {} bytes, {} decoded frames, {} ms",
        jpeg.len(),
        n_decoded,
        started.elapsed().as_millis()
    );
    Ok(Still { jpeg, frame_tai_ns })
}

/// The frame the player shows at `tai_ns`: the latest at or before it, else
/// the first. `frames` is in time order.
fn frame_at<T>(frames: Vec<(i64, T)>, tai_ns: i64) -> Option<(i64, T)> {
    let at = frames
        .partition_point(|(k, _)| *k <= tai_ns)
        .saturating_sub(1);
    frames.into_iter().nth(at)
}

/// A pipeline that is set to `Null` when this goes out of scope, on every
/// path out of a function.
struct NullOnDrop(gst::Pipeline);

impl Drop for NullOnDrop {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

/// The first error on the pipeline's bus, for a message.
fn bus_error(pipeline: &gst::Pipeline) -> Option<String> {
    let msg = pipeline.bus()?.pop_filtered(&[gst::MessageType::Error])?;
    match msg.view() {
        gst::MessageView::Error(e) => Some(e.error().to_string()),
        _ => None,
    }
}

/// One NV12 frame (system memory) to a JPEG of [`REPLAY_STILL_WIDTH`] pixels
/// across, in a pipeline made for it: `appsrc ! videoconvert ! videoscale !
/// capsfilter ! jpegenc ! appsink`. No closure holds the pipeline or an
/// element, and the pipeline is `Null` on return.
fn encode_jpeg(frame: &gst::Buffer, caps: &gst::Caps) -> Result<Vec<u8>, StillError> {
    let fail = |m: &str| StillError::Decode(format!("encoding the still: {}", m));
    // A width alone leaves videoscale free to keep the source's height, so
    // the height follows the source's aspect, to an even number.
    let size = caps
        .structure(0)
        .ok_or_else(|| fail("the frame has no caps"))?;
    let src_w = i64::from(size.get::<i32>("width").unwrap_or(0));
    let src_h = i64::from(size.get::<i32>("height").unwrap_or(0));
    if src_w <= 0 || src_h <= 0 {
        return Err(fail("the frame has no size"));
    }
    let scaled = (src_h * i64::from(REPLAY_STILL_WIDTH) + src_w / 2) / src_w;
    let height = (scaled / 2 * 2).max(2);
    let desc = format!(
        "appsrc name=src format=time ! videoconvert ! videoscale ! \
         video/x-raw,width={},height={} ! jpegenc ! appsink name=sink sync=false",
        REPLAY_STILL_WIDTH, height
    );
    let pipeline = gst::parse::launch(&desc)
        .map_err(|e| fail(&e.to_string()))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| fail("not a pipeline"))?;
    #[cfg(test)]
    super::decode::track_pipeline(&pipeline);
    let pipeline = NullOnDrop(pipeline);
    let p = &pipeline.0;
    let src = p
        .by_name("src")
        .and_then(|e| e.downcast::<gst_app::AppSrc>().ok())
        .ok_or_else(|| fail("no appsrc"))?;
    let sink = p
        .by_name("sink")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .ok_or_else(|| fail("no appsink"))?;
    crate::gst::thread_priority::reset_streaming_threads(p);
    src.set_caps(Some(caps));
    // The frame's memory is shared; its time is the stream's start.
    let mut buffer = frame.copy();
    {
        let b = buffer.get_mut().ok_or_else(|| fail("buffer is shared"))?;
        b.set_pts(gst::ClockTime::ZERO);
        b.set_dts(gst::ClockTime::NONE);
        b.set_duration(gst::ClockTime::NONE);
    }
    p.set_state(gst::State::Playing)
        .map_err(|e| fail(&e.to_string()))?;
    src.push_buffer(buffer)
        .map_err(|e| fail(&format!("{:?}", e)))?;
    let _ = src.end_of_stream();
    let Some(sample) = sink.try_pull_sample(ENCODE_TIMEOUT) else {
        return Err(fail(
            &bus_error(p).unwrap_or_else(|| "no picture".to_string()),
        ));
    };
    let out = sample.buffer().ok_or_else(|| fail("no buffer"))?;
    let map = out.map_readable().map_err(|_| fail("unreadable buffer"))?;
    Ok(map.as_slice().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::builtin::mediaplayer::replay::source::{Location, SourceInfo};
    use async_trait::async_trait;
    use std::collections::{BTreeMap, HashMap};
    use strom_types::block::{BlockInstance, Position};

    const BASE: i64 = 1_800_000_000_000_000_000;
    const FRAME: i64 = 40_000_000;
    const SOURCE: &str = "6f1b5a3e-0f0c-4a9e-9f5d-0b6a1c2d3e4f";

    /// One second of a moving ball, 25 fps, H.264 in MPEG-TS with B-frames
    /// (x264enc `bframes=2`, no `tune=zerolatency`, which would make none).
    fn ball_ts(width: u32, height: u32) -> Vec<u8> {
        gst::init().unwrap();
        let desc = format!(
            "videotestsrc pattern=ball num-buffers=25 ! \
             video/x-raw,width={},height={},framerate=25/1 ! \
             x264enc bframes=2 key-int-max=25 ! h264parse ! mpegtsmux ! \
             appsink name=sink sync=false",
            width, height
        );
        let p = gst::parse::launch(&desc)
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        let sink = p
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        let mut out = Vec::new();
        while let Ok(s) = sink.pull_sample() {
            out.extend_from_slice(&s.buffer().unwrap().map_readable().unwrap());
        }
        p.set_state(gst::State::Null).unwrap();
        out
    }

    fn seg() -> Segment {
        Segment {
            start_ns: BASE,
            end_ns: BASE + 25 * FRAME,
            ts_offset_ns: 0,
            object_start_ns: None,
            object_id: "o".into(),
            location: Location::Urls(vec![]),
        }
    }

    /// Width and height from a JPEG's start-of-frame marker.
    fn jpeg_size(j: &[u8]) -> (u32, u32) {
        assert_eq!(&j[..2], &[0xFF, 0xD8], "not a JPEG");
        let mut i = 2;
        while i + 9 < j.len() {
            assert_eq!(j[i], 0xFF);
            let marker = j[i + 1];
            let len = ((j[i + 2] as usize) << 8) | j[i + 3] as usize;
            if (0xC0..=0xC2).contains(&marker) {
                let h = ((j[i + 5] as u32) << 8) | j[i + 6] as u32;
                let w = ((j[i + 7] as u32) << 8) | j[i + 8] as u32;
                return (w, h);
            }
            i += 2 + len;
        }
        panic!("no frame header in the JPEG");
    }

    fn still_at(bytes: &[u8], tai: i64) -> Result<Still, StillError> {
        decode_still(
            bytes.to_vec(),
            &seg(),
            Some("video/mp2t"),
            Some((25, 1)),
            tai,
        )
    }

    /// The frame is the latest at or before the time, on the segment's grid:
    /// inside a frame, on a frame's start, on the segment's first frame, at
    /// its last. The ball moves, so a different frame is a different JPEG.
    /// The stream has B-frames, so a wrong order from the decoder would pick
    /// the wrong picture.
    #[test]
    fn the_frame_is_the_one_playback_shows() {
        let ts = ball_ts(640, 360);
        let at = |k: i64, plus: i64| still_at(&ts, BASE + k * FRAME + plus).unwrap();
        let ten = at(10, 0);
        assert_eq!(ten.frame_tai_ns, BASE + 10 * FRAME);
        assert_eq!(at(10, 39_000_000).frame_tai_ns, BASE + 10 * FRAME);
        assert_eq!(at(10, 39_000_000).jpeg, ten.jpeg);
        assert_eq!(at(11, 0).frame_tai_ns, BASE + 11 * FRAME);
        assert_ne!(at(11, 0).jpeg, ten.jpeg);
        // The edges of the segment.
        assert_eq!(at(0, 0).frame_tai_ns, BASE);
        assert_eq!(at(24, 39_000_000).frame_tai_ns, BASE + 24 * FRAME);
        // 640x360 becomes 320x180.
        assert_eq!(jpeg_size(&ten.jpeg), (REPLAY_STILL_WIDTH, 180));
    }

    /// One second at 25 fps, 320x240, H.264 in MPEG-TS with B-frames, where
    /// frame `k` is a flat picture of luma `16 + 8 * k`: the frame index can
    /// be read back from a picture's mean luma. B-frames are fixed on
    /// (`bframes=2`, `b-adapt=false`, no `tune=zerolatency`).
    fn level_ts() -> Vec<u8> {
        gst::init().unwrap();
        let (w, h) = (320usize, 240usize);
        let p = gst::parse::launch(
            "appsrc name=src format=time caps=video/x-raw,format=I420,width=320,height=240,\
             framerate=25/1 ! x264enc bframes=2 b-adapt=false key-int-max=25 ! h264parse ! \
             mpegtsmux ! appsink name=sink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let src = p
            .by_name("src")
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let sink = p
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        for k in 0..25u8 {
            let mut data = vec![16 + 8 * k; w * h];
            data.resize(w * h + w * h / 2, 128);
            let mut b = gst::Buffer::from_slice(data);
            {
                let m = b.get_mut().unwrap();
                m.set_pts(gst::ClockTime::from_nseconds(k as u64 * FRAME as u64));
                m.set_duration(gst::ClockTime::from_nseconds(FRAME as u64));
            }
            src.push_buffer(b).unwrap();
        }
        src.end_of_stream().unwrap();
        let mut out = Vec::new();
        while let Ok(s) = sink.pull_sample() {
            out.extend_from_slice(&s.buffer().unwrap().map_readable().unwrap());
        }
        p.set_state(gst::State::Null).unwrap();
        out
    }

    /// Mean of the first `w * h` bytes: the luma plane of an NV12 or I420
    /// frame whose rows are `w` bytes long.
    fn mean_luma(buffer: &gst::BufferRef, w: usize, h: usize) -> f64 {
        let map = buffer.map_readable().unwrap();
        let y = &map.as_slice()[..w * h];
        y.iter().map(|v| f64::from(*v)).sum::<f64>() / (w * h) as f64
    }

    /// The mean luma of a JPEG, decoded with `jpegdec` to I420.
    fn jpeg_luma(jpeg: &[u8]) -> f64 {
        let p = gst::parse::launch(
            "appsrc name=src caps=image/jpeg ! jpegdec ! videoconvert ! \
             video/x-raw,format=I420 ! appsink name=sink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let src = p
            .by_name("src")
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let sink = p
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        src.push_buffer(gst::Buffer::from_slice(jpeg.to_vec()))
            .unwrap();
        src.end_of_stream().unwrap();
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(10))
            .expect("the JPEG did not decode");
        let s = sample.caps().unwrap().structure(0).unwrap().to_owned();
        let w = s.get::<i32>("width").unwrap() as usize;
        let h = s.get::<i32>("height").unwrap() as usize;
        let luma = mean_luma(sample.buffer().unwrap(), w, h);
        p.set_state(gst::State::Null).unwrap();
        luma
    }

    /// The picture is the one the replay player's path has at that time.
    /// The source's frame `k` is a flat picture of its own luma, with
    /// B-frames. The test decodes the segment as the player does
    /// (`decode_bytes`, `map_to_grid`), takes the frame the player shows at
    /// each time, then reads the frame back from the still's JPEG (by the
    /// nearest luma among the player path's frames) and wants the same
    /// frame, within two.
    #[test]
    fn the_picture_is_the_one_the_player_path_has() {
        let ts = level_ts();
        let decoded = decode_bytes(
            Arc::new(ts.clone()),
            Some("video/mp2t"),
            cpu_decoder().unwrap(),
            decode_timeout(seg().duration_ns()),
            &PipelineThreads::Outside,
        )
        .unwrap();
        let size = decoded.caps.structure(0).unwrap().to_owned();
        let w = size.get::<i32>("width").unwrap() as usize;
        let h = size.get::<i32>("height").unwrap() as usize;
        let grid = FrameGrid::new(25, 1, seg().first_sample_tai()).unwrap();
        let player = map_to_grid(&seg(), &grid, decoded.frames, decoded.first_pts);
        assert_eq!(player.len(), 25);
        let lumas: Vec<f64> = player.iter().map(|(_, b)| mean_luma(b, w, h)).collect();
        // Each frame reads back as its own level, in time order.
        assert!(
            lumas.windows(2).all(|p| p[1] > p[0] + 4.0),
            "the player path's frames are not in level order: {:?}",
            lumas
        );
        for (k, plus) in [(0, 0), (3, 17_000_000), (12, 0), (19, 39_000_000), (24, 5)] {
            let t = BASE + k * FRAME + plus;
            let want = player.partition_point(|(f, _)| *f <= t).saturating_sub(1);
            let still = still_at(&ts, t).unwrap();
            assert_eq!(still.frame_tai_ns, player[want].0, "time of the frame");
            let shown = jpeg_luma(&still.jpeg);
            let got = lumas
                .iter()
                .enumerate()
                .min_by(|a, b| (a.1 - shown).abs().total_cmp(&(b.1 - shown).abs()))
                .map(|(i, _)| i)
                .unwrap();
            assert!(
                got.abs_diff(want) <= 2,
                "t = frame {}+{} ns: the player path shows frame {}, the JPEG is frame {} \
                 (luma {:.1}, the frames' {:?})",
                k,
                plus,
                want,
                got,
                shown,
                lumas
            );
        }
    }

    /// Wait up to five seconds for every pipeline to be freed: a failed
    /// decode is torn down on a thread of its own.
    fn all_freed(pipelines: &[gst::glib::WeakRef<gst::Pipeline>]) -> bool {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if pipelines.iter().all(|p| p.upgrade().is_none()) {
                return true;
            }
            if std::time::Instant::now() >= until {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// A still, made or failed, leaves none of its pipelines alive: the
    /// decode's and the encode's are both gone (a `WeakRef` to each no
    /// longer upgrades).
    #[test]
    fn nothing_is_left_after_a_still_or_a_failed_decode() {
        let ts = ball_ts(320, 240);
        let _ = super::super::decode::take_tracked();
        still_at(&ts, BASE + 3 * FRAME).unwrap();
        let made = super::super::decode::take_tracked();
        assert_eq!(made.len(), 2, "one decode pipeline and one encode pipeline");
        assert!(all_freed(&made), "a pipeline of a still is still alive");

        let bad: Vec<u8> = (0..188 * 200u32).map(|i| (i * 7919 % 251) as u8).collect();
        assert!(still_at(&bad, BASE).is_err());
        let made = super::super::decode::take_tracked();
        assert!(!made.is_empty(), "the failed decode made no pipeline");
        assert!(all_freed(&made), "a pipeline of a failed decode is alive");
    }

    /// A segment that does not decode is an error, not a hang.
    #[test]
    fn garbage_is_a_decode_error() {
        let bytes: Vec<u8> = (0..188 * 200u32).map(|i| (i * 7919 % 251) as u8).collect();
        let e = still_at(&bytes, BASE).unwrap_err();
        assert!(
            matches!(e, StillError::Decode(_) | StillError::Unsupported(_)),
            "{:?}",
            e
        );
    }

    #[test]
    fn the_pipeline_is_null_when_the_guard_goes() {
        gst::init().unwrap();
        let p = gst::Pipeline::new();
        let keep = p.clone();
        let guard = NullOnDrop(p);
        keep.set_state(gst::State::Playing).unwrap();
        drop(guard);
        assert_eq!(keep.current_state(), gst::State::Null);
    }

    #[test]
    fn frame_at_picks_the_latest_at_or_before() {
        let frames = || vec![(10, 'a'), (20, 'b'), (30, 'c')];
        assert_eq!(frame_at(frames(), 20), Some((20, 'b')));
        assert_eq!(frame_at(frames(), 29), Some((20, 'b')));
        assert_eq!(frame_at(frames(), 99), Some((30, 'c')));
        // Before the first: the first.
        assert_eq!(frame_at(frames(), 5), Some((10, 'a')));
        assert_eq!(frame_at::<char>(vec![], 5), None);
    }

    #[test]
    fn one_still_at_a_time() {
        let limit = StillLimit::new();
        let first = limit.take();
        assert!(first.is_some());
        assert!(limit.take().is_none());
        drop(first);
        assert!(limit.take().is_some());
    }

    #[test]
    fn the_time_is_t_or_utc_and_the_offset_is_taken_off() {
        let q = |t: Option<&str>, utc: Option<&str>| ReplayStillQuery {
            t: t.map(str::to_string),
            utc: utc.map(str::to_string),
        };
        assert_eq!(group_time(&q(Some("1500"), None)), Ok(1500));
        assert_eq!(group_time(&q(Some("-7"), None)), Ok(-7));
        let utc = group_time(&q(None, Some("2026-11-24T13:21:56.080Z"))).unwrap();
        assert_eq!(
            strom_types::tai::tai_to_utc_ns(utc),
            strom_types::tai::parse_utc("2026-11-24T13:21:56.080Z").unwrap()
        );
        for bad in [q(None, None), q(Some("1"), Some("2026-11-24T13:21:56Z"))] {
            assert_eq!(group_time(&bad).unwrap_err().code(), "invalid");
        }
        assert_eq!(
            group_time(&q(Some("x"), None)).unwrap_err().code(),
            "invalid"
        );
        assert_eq!(
            group_time(&q(None, Some("x"))).unwrap_err().code(),
            "invalid"
        );
        // The group's time is the source's plus the offset.
        assert_eq!(source_time(1_200, 200), 1_000);
        assert_eq!(source_time(1_000, -200), 1_200);
    }

    fn player(source: &str, extra: &[(&str, PropertyValue)]) -> BlockInstance {
        let mut properties: HashMap<String, PropertyValue> = HashMap::from([
            ("mode".to_string(), PropertyValue::String("timeline".into())),
            (
                SOURCE_PROPERTY.to_string(),
                PropertyValue::String(source.to_string()),
            ),
        ]);
        for (k, v) in extra {
            properties.insert(k.to_string(), v.clone());
        }
        BlockInstance {
            id: "p".to_string(),
            block_definition_id: MEDIA_PLAYER_BLOCK_ID.to_string(),
            name: None,
            properties,
            position: Position { x: 0.0, y: 0.0 },
            runtime_data: None,
            computed_external_pads: None,
        }
    }

    fn uri(id: &str) -> String {
        format!("tams+https://gateway.example.com/flows/{}", id)
    }

    /// The offset is the flow's `source_offsets_ms` for the source (by id or
    /// URI), else the player's own `offset_ms` when it shows that source,
    /// else none. A flow with no replay player on a TAMS source, or a source
    /// id that is not a UUID, is refused.
    #[test]
    fn access_reads_the_offset_from_the_flow() {
        let id = uuid::Uuid::new_v4();
        let other = "0a0a0a0a-0a0a-4a0a-8a0a-0a0a0a0a0a0a";
        let mut flow = Flow::new("f");
        assert_eq!(
            access(id, &flow, SOURCE).err(),
            Some(StillError::NoTamsSource)
        );
        let own = [("offset_ms", PropertyValue::Int(150))];
        flow.blocks.push(player(&uri(SOURCE), &own));
        // Its own offset, for the source it shows.
        assert_eq!(access(id, &flow, SOURCE).unwrap().offset_ns, 150 * MS);
        // Another source of the same store: none.
        assert_eq!(access(id, &flow, other).unwrap().offset_ns, 0);
        // The flow's offset wins, by id or by URI.
        flow.properties.source_offsets_ms = BTreeMap::from([(SOURCE.to_string(), -40)]);
        assert_eq!(access(id, &flow, SOURCE).unwrap().offset_ns, -40 * MS);
        flow.properties.source_offsets_ms = BTreeMap::from([(uri(SOURCE), 90)]);
        assert_eq!(access(id, &flow, SOURCE).unwrap().offset_ns, 90 * MS);
        assert_eq!(
            access(id, &flow, "../x").err().map(|e| e.code()),
            Some("invalid")
        );
        // A local source is no access.
        let mut local = Flow::new("l");
        local.blocks.push(player("/media/dir", &[]));
        assert_eq!(
            access(id, &local, SOURCE).err(),
            Some(StillError::NoTamsSource)
        );
    }

    /// A stand-in store with one segment (or none).
    struct Store {
        seg: Option<Segment>,
        bytes: Vec<u8>,
        known: bool,
        fetches: std::sync::atomic::AtomicUsize,
    }

    impl Store {
        fn new(seg: Option<Segment>, bytes: Vec<u8>) -> Arc<Self> {
            Arc::new(Self {
                seg,
                bytes,
                known: true,
                fetches: Default::default(),
            })
        }
    }

    #[async_trait]
    impl SourceIndex for Store {
        fn describe(&self) -> String {
            "stand-in".into()
        }
        fn may_grow(&self) -> bool {
            false
        }
        async fn info(&self) -> anyhow::Result<SourceInfo> {
            if !self.known {
                return Err(anyhow::Error::new(super::super::source::Gone("x".into())));
            }
            Ok(SourceInfo {
                frame_rate: Some((25, 1)),
                container: Some("video/mp2t".into()),
                codec: None,
                absolute_time: true,
                audio_ids: None,
            })
        }
        async fn list(&self, start_ns: i64, end_ns: i64) -> anyhow::Result<Vec<Segment>> {
            Ok(self
                .seg
                .iter()
                .filter(|s| s.start_ns < end_ns && s.end_ns > start_ns)
                .cloned()
                .collect())
        }
        async fn first(&self) -> anyhow::Result<Option<Segment>> {
            Ok(self.seg.clone().map(|mut s| {
                s.end_ns = s.start_ns + 1;
                s
            }))
        }
        async fn last(&self) -> anyhow::Result<Option<Segment>> {
            // A store with a hole: media before and after the segment.
            Ok(self.seg.clone().map(|mut s| {
                s.start_ns += 60_000_000_000;
                s.end_ns += 60_000_000_000;
                s
            }))
        }
        async fn fetch(&self, _segment: &Segment) -> anyhow::Result<Vec<u8>> {
            self.fetches
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self.bytes.clone())
        }
    }

    /// Own limit per test: the server's static one is shared by every test.
    fn limit() -> &'static StillLimit {
        Box::leak(Box::new(StillLimit::new()))
    }

    #[tokio::test]
    async fn a_still_from_a_store_and_its_errors() {
        let ts = ball_ts(320, 240);
        let store = Store::new(Some(seg()), ts);
        let l = limit();
        let ok = make_still(l, store.clone(), BASE + 3 * FRAME + 1)
            .await
            .unwrap();
        assert_eq!(ok.frame_tai_ns, BASE + 3 * FRAME);
        assert_eq!(jpeg_size(&ok.jpeg), (REPLAY_STILL_WIDTH, 240));
        // The slot is free after a still.
        assert!(l.take().is_some());

        // A hole between media, and a time outside the store.
        let e = make_still(l, store.clone(), BASE + 30_000_000_000).await;
        assert_eq!(e.err(), Some(StillError::Gap));
        let e = make_still(l, store.clone(), BASE - 1_000_000_000).await;
        assert_eq!(e.err(), Some(StillError::OutOfRange));
        // Neither fetched anything.
        assert_eq!(store.fetches.load(std::sync::atomic::Ordering::Relaxed), 1);

        // A segment that does not decode, then the slot is free again.
        let bad = Store::new(Some(seg()), vec![0u8; 188 * 50]);
        let e = make_still(l, bad, BASE).await.err().unwrap();
        assert!(
            matches!(e, StillError::Decode(_) | StillError::Unsupported(_)),
            "{:?}",
            e
        );
        assert!(l.take().is_some());

        // A source the store does not know.
        let unknown = Arc::new(Store {
            seg: None,
            bytes: vec![],
            known: false,
            fetches: Default::default(),
        });
        let e = make_still(l, unknown, BASE).await;
        assert_eq!(e.err(), Some(StillError::UnknownSource));
    }

    /// While one still is being made, another is refused and fetches
    /// nothing.
    #[tokio::test]
    async fn a_second_still_is_refused_while_one_runs() {
        let store = Store::new(Some(seg()), ball_ts(320, 240));
        let l = limit();
        let held = l.take().unwrap();
        let e = make_still(l, store.clone(), BASE).await;
        assert_eq!(e.err(), Some(StillError::Busy));
        assert_eq!(store.fetches.load(std::sync::atomic::Ordering::Relaxed), 0);
        drop(held);
        assert!(make_still(l, store, BASE).await.is_ok());
    }
}
