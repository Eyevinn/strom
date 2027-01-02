//! Replay player engine: index + coded-bytes cache + frame store + output tick.
//!
//! - The fetcher ([`super::cache`]) keeps the index and the coded bytes around
//!   the group cursor, asynchronously.
//! - Decode workers turn whole segments whose bytes have arrived into decoded
//!   frames placed on the group's TAI frame grid.
//! - A scheduler keeps the segments around the cursor decoded, ahead in the
//!   direction of travel, and evicts the rest. Once playback has ended, the
//!   player frees all but the picture shown (`ended`).
//! - The output tick runs on the flow clock, one frame period at a time. Each
//!   tick asks the group timeline for the frame at that running time and
//!   pushes the cached frame, restamped with the tick's running time and
//!   carrying its TAI as a reference timestamp. Pause repeats a frame, slow
//!   motion repeats frames, reverse walks backwards: the output never stops,
//!   flushes or seeks, and never waits on the network.
//! - Offline (a list of [`ExportClip`]s to export), the player's own group (never shared)
//!   runs on a frame counter instead
//!   ([`super::timeline::TimeSource::Counter`]): the tick is output
//!   frame `k`, running time `k * period`. It waits for the frame to be
//!   decoded instead of repeating the last one, pushes with backpressure
//!   (a blocking, non-live appsrc), and ends the stream at the clip's out
//!   point of the last clip (the clips play back to back, the frame counter and
//!   the audio clock go on across them). Same timeline, same frames, as fast
//!   as downstream goes.
//! - A source switch (`lane`) puts a second index, fetcher and frame store
//!   beside the first, behind the same decoders and output: no rebuild. The
//!   tick holds the last picture until the new source has the one for the
//!   cursor, then shows the new source.

use super::super::bridge::NetworkBuffer;
use super::audio::{self, AudioClip, AudioOut, AudioStore, Want};
use super::audio_tracks::{self, TrackOutputs};
use super::backoff::{worth_warning, Backoff};
#[cfg(test)]
use super::cache::Hold;
use super::cache::{by_urgency, within_budget, Fetcher, SegmentStore};
use super::decode::{
    caps_frame_rate, choose_memory, decode_timeout, demux_av, demux_bytes, map_to_grid, origin_pts,
    pick_decoder, preroll_tail, CodedFrame, DecodeError, DemuxedAudio, FrameMemory,
    PipelineThreads, SegmentDecoder, WorkerPool,
};
use super::lock_waits::{self, Waited};
use super::source::{Segment, SourceIndex};
use super::video_transition::ClipVideo;

/// How much of a looping cue's start stays decoded (source time).
const LOOP_HEAD_NS: i64 = 2 * S;

/// Add the segments at a loop's start to the wanted set (once each), so
/// they are not evicted while play runs towards the loop's end.
fn pin_loop_head(wanted: &mut Vec<Arc<Segment>>, head: Vec<Arc<Segment>>) {
    for s in head {
        if !wanted.iter().any(|w| w.start_ns == s.start_ns) {
            wanted.push(s);
        }
    }
}
use super::timeline::{
    tick_rt, Clip, DecodeRecord, OpenedSource, PlayerConfig, PlayerStats, ReplayTimeline,
    SourceControl, SourceIdent,
};
use crate::gst::frame_rate::estimate_frame_rate;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use strom_types::replay::ReplayTransition;
use tracing::{debug, info, warn};

mod ended;
mod holding;
pub(super) mod idle_close;
mod jobs;
mod lane;
#[cfg(test)]
pub(super) mod lane_watch;
mod live_transitions;
mod live_video;
mod release;
#[cfg(test)]
pub(super) mod slow_release;
mod stall;
mod tick_times;
mod transitions;
mod video;

use holding::{Holding, IdleEdge, OpenDecoder};
use idle_close::IdleClose;
pub use lane::SWITCH_TIMEOUT;
use lane::{Decode, Lane, Lanes, Settle, SourceFacts};

const S: i64 = 1_000_000_000;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Default budget for one player's decoded frames (1080p NV12 is about
/// 3 MB a frame), in the memory they are decoded into: GPU memory when the
/// frames are in CUDA or GL memory. `STROM_REPLAY_DECODED_MB` overrides it.
/// Per player, on top of the coded budget (see `cache.rs`). A live video
/// transition's pictures come out of it too, and one that does not fit is
/// shortened or cut: estimates per side of a 1000 ms mix, not measured, are
/// 160 MB at 1080p50 and 630 MB at 2160p50, so 2160p needs a higher value.
const DEFAULT_DECODED_BUDGET_MB: u64 = 768;
/// Decode workers per player, each with its own long-lived decoder.
const DECODE_WORKERS: usize = 2;
/// Segments kept decoded whatever the budget: the one under the cursor and
/// the next.
const MIN_DECODED_SEGMENTS: usize = 2;
/// Upper bound of the decoded window ahead of the cursor, seconds.
pub const MAX_DECODE_AHEAD_S: u64 = 30;
/// Offline: longest wait for the media, and then for one frame, before the
/// export fails (a fetch or decode that never succeeds).
const OFFLINE_FRAME_TIMEOUT: Duration = Duration::from_secs(30);
/// Offline: longest wait for the bytes of a segment that only the edge fade of
/// a tick's audio depends on (see `wait_audio`).
const OFFLINE_FADE_FETCH_TIMEOUT: Duration = Duration::from_secs(2);

/// One decoded segment: the TAI of its first and last frame, and the bytes
/// they hold.
#[derive(Debug, Clone, Copy)]
struct DecodedSegment {
    first: i64,
    last: i64,
    bytes: u64,
}

/// Decoded frames by their own TAI (see `map_to_grid`), and which frames
/// each decoded segment contributed (for eviction).
#[derive(Default)]
struct FrameStore {
    frames: BTreeMap<i64, gst::Buffer>,
    segments: HashMap<i64, DecodedSegment>,
    /// The segments whose audio decode has finished, so an offline export
    /// knows its audio is complete (`wait_audio`), with the audio tracks each
    /// gave: 0 for a segment without sound (`preflight_audio_tracks`).
    audio_done: HashMap<i64, usize>,
    /// The last coded AAC frames of each decoded segment's tracks, by segment
    /// start: the preroll of the segment after it. Kept and evicted with the
    /// frames (their bytes count in the segment's).
    tails: HashMap<i64, Vec<Vec<CodedFrame>>>,
    /// The layout each decoded segment came out in, by segment start.
    layouts: HashMap<i64, gst::Caps>,
    /// Decoded bytes per second of media, from the latest decode: the size
    /// estimate of a segment not decoded yet.
    bytes_per_s: f64,
    /// The segments' audio, on the same timeline, kept and evicted with
    /// their frames (its bytes count in the segment's).
    audio: AudioStore,
    /// A segment cut down to the one picture kept when playback ended (see
    /// `ended`): it is decoded again when wanted.
    stub: Option<i64>,
}

impl FrameStore {
    /// Whether the segment that starts at `start` needs no decode.
    fn is_decoded(&self, start: i64) -> bool {
        self.segments.contains_key(&start) && self.stub != Some(start)
    }

    /// Drop the segments not in `keep` and their frames, returned so they
    /// can be freed outside the lock. A frame in the span of a segment that
    /// stays may be that segment's too (overlapping segments): it stays, or
    /// that segment would count as decoded with frames missing.
    fn evict_except(&mut self, keep: &HashSet<i64>) -> Vec<gst::Buffer> {
        let evict: Vec<DecodedSegment> = self
            .segments
            .iter()
            .filter(|(k, _)| !keep.contains(k))
            .map(|(_, d)| *d)
            .collect();
        self.segments.retain(|k, _| keep.contains(k));
        self.layouts.retain(|k, _| keep.contains(k));
        self.audio_done.retain(|k, _| keep.contains(k));
        self.tails.retain(|k, _| keep.contains(k));
        self.audio.evict_except(keep);
        self.stub = self.stub.filter(|k| keep.contains(k));
        let kept: Vec<(i64, i64)> = self.segments.values().map(|d| (d.first, d.last)).collect();
        let mut doomed = Vec::new();
        for d in evict {
            let frames: Vec<i64> = self
                .frames
                .range(d.first..=d.last)
                .map(|(f, _)| *f)
                .filter(|f| !kept.iter().any(|&(a, b)| a <= *f && *f <= b))
                .collect();
            doomed.extend(frames.iter().filter_map(|f| self.frames.remove(f)));
        }
        doomed
    }

    /// The layout of the decoded segment that holds the frame at `ts`.
    fn caps_at(&self, ts: i64) -> Option<gst::Caps> {
        self.segments
            .iter()
            .find(|(_, d)| d.first <= ts && ts <= d.last)
            .and_then(|(k, _)| self.layouts.get(k).cloned())
    }

    /// What the store holds, for the message of an export that waits for a
    /// frame that never comes: the frames' span and each segment's first and
    /// last frame, so a missing picture can be told from a missing segment.
    fn describe(&self) -> String {
        let span = match (self.frames.keys().next(), self.frames.keys().next_back()) {
            (Some(a), Some(b)) => format!(
                "{} frames from {} to {}",
                self.frames.len(),
                super::timeline::tai_string(*a),
                super::timeline::tai_string(*b)
            ),
            _ => "no frames".to_string(),
        };
        let mut segs: Vec<(&i64, &DecodedSegment)> = self.segments.iter().collect();
        segs.sort_by_key(|(k, _)| **k);
        let segs: Vec<String> = segs
            .iter()
            .map(|(k, d)| {
                format!(
                    "{} holds {} to {}",
                    super::timeline::tai_string(**k),
                    super::timeline::tai_string(d.first),
                    super::timeline::tai_string(d.last)
                )
            })
            .collect();
        format!("{}; segments: [{}]", span, segs.join(", "))
    }

    /// Decoded size of a segment, or an estimate.
    fn size_of(&self, seg: &Segment) -> u64 {
        match self.segments.get(&seg.start_ns) {
            Some(d) if self.is_decoded(seg.start_ns) => d.bytes,
            _ => (self.bytes_per_s * seg.duration_ns() as f64 / 1e9) as u64,
        }
    }
}

/// The frame that holds `t`: the latest that starts at or before it, if the
/// next frame would not have started yet (`period_ns`, rounded up). By its
/// own start, not by a frame number on the player's grid: a source that
/// changed its frame phase (a restart) is shown at its real times.
fn frame_holding<B: Clone>(frames: &BTreeMap<i64, B>, t: i64, period_ns: i64) -> Option<(i64, B)> {
    let (&ft, b) = frames.range(..=t).next_back()?;
    (t - ft < period_ns).then(|| (ft, b.clone()))
}

/// A decoded frame and its own TAI.
type TaiFrame = (i64, gst::Buffer);

/// The last decoded frame of `seg`, if it is decoded.
fn held_in(store: &FrameStore, seg: &Segment) -> Option<TaiFrame> {
    let last = store.segments.get(&seg.start_ns)?.last;
    store.frames.get(&last).map(|b| (last, b.clone()))
}

/// What [`held_in_short`] found, with the start of the short segment.
enum ShortPick {
    Show(i64, TaiFrame),
    /// Every listed segment is decoded and none of them, nor the clip, has a
    /// picture for the tick.
    NoPicture(i64),
}

/// Offline: what to show at `t` when the timerange of a decoded segment
/// covers it and no frame holds it (the segment gave fewer frames than its
/// timerange). `listed` is what the index has from
/// `t` on, by start. The latest picture of the clip at or before `t`: one
/// from after `floor` in the store, or `last`, the one pushed last (its
/// segment may be evicted). A clip that starts on missing frames has neither
/// and gets the first frame after `t`, once every segment up to it is decoded.
/// With no such frame and every listed segment decoded there is nothing to
/// show. `None`: not decoded yet, or not such a case.
fn held_in_short(
    store: &FrameStore,
    listed: &[Arc<Segment>],
    t: i64,
    floor: i64,
    last: Option<&TaiFrame>,
) -> Option<ShortPick> {
    let decoded = |s: &Arc<Segment>| store.segments.contains_key(&s.start_ns);
    let covers = |s: &&Arc<Segment>| s.start_ns <= t && t < s.end_ns;
    let seg = listed.iter().filter(covers).map(|s| s.start_ns).max()?;
    if !listed.iter().filter(covers).all(decoded) {
        return None;
    }
    let stored = store
        .frames
        .range(..=t)
        .next_back()
        .filter(|(f, _)| **f > floor)
        .map(|(f, b)| (*f, b.clone()));
    let pushed = last.filter(|l| l.0 <= t).cloned();
    if let Some(f) = stored.into_iter().chain(pushed).max_by_key(|f| f.0) {
        return Some(ShortPick::Show(seg, f));
    }
    let Some((&ft, b)) = store.frames.range(t..).next() else {
        return listed
            .iter()
            .all(decoded)
            .then_some(ShortPick::NoPicture(seg));
    };
    listed
        .iter()
        .take_while(|s| s.start_ns <= ft)
        .all(decoded)
        .then(|| ShortPick::Show(seg, (ft, b.clone())))
}

/// Why an export has nothing to show at `t`, in the short segment that starts
/// at `segment`.
fn no_picture_to_show(segment: i64, t: i64) -> String {
    format!(
        "the segment at TAI {} gave fewer frames than its timerange: \
         there is no picture to show at TAI {}",
        super::timeline::tai_string(segment),
        super::timeline::tai_string(t)
    )
}

/// The picture of an offline tick (see `ReplayPlayer::wait_frame`).
struct OfflinePick {
    ft: i64,
    buffer: gst::Buffer,
    /// The hole of the recording the tick is in.
    gap: Option<(i64, i64)>,
    /// The start of the segment that is short of the tick's frame.
    short: Option<i64>,
}

/// How a player opens another source for a switch: from a URI as the
/// `source` property takes it, with the block's auth and media path.
pub type OpenSource = dyn Fn(&str) -> Result<OpenedSource, String> + Send + Sync;

/// A clip of an export and which of the source's audio tracks it plays.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportClip {
    pub clip: Clip,
    /// The tracks heard (0-based): `None` = all, empty = silence.
    pub audio_tracks: Option<Vec<u32>>,
    /// The clip's own source, in the player's `source` form; `None` = the
    /// player's source.
    pub source: Option<String>,
    /// The audio transition into this clip from the one before; `None` = a
    /// cut. Not used on the first clip.
    pub transition: Option<ReplayTransition>,
    /// Fade-in from the in point, ms; used on the first clip only.
    pub fade_in_ms: i64,
    /// Fade-out to the out point, ms; used on the last clip only.
    pub fade_out_ms: i64,
    /// The video transition and fades.
    pub video: ClipVideo,
}

/// What a player outputs: at which rate, and paced how.
#[derive(Clone, Default)]
pub struct Output {
    /// Output frame rate; `None` = the source's own rate.
    pub rate: Option<(u32, u32)>,
    /// Offline: the clips to play back to back, once, on the frame counter.
    /// Empty = live, on the flow clock.
    pub clips: Vec<ExportClip>,
    /// The player's replay properties and identity.
    pub config: PlayerConfig,
    /// The `source` property as given, and how to open another source; a
    /// player without it cannot switch source.
    pub switching: Option<(String, Arc<OpenSource>)>,
    /// The source may change layout over time (`layout_changes`): the output
    /// follows the frame shown. Off: a segment in another layout than the
    /// output's is refused.
    pub layout_changes: bool,
}

pub struct ReplayPlayer {
    pub block_id: String,
    timeline: Arc<ReplayTimeline>,
    pub stats: Arc<PlayerStats>,
    /// Lock order: `lanes` before any lock of a lane.
    lanes: Mutex<Lanes>,
    switching: Option<Arc<OpenSource>>,
    /// Offline: the player's own source as given, and how to open the source
    /// of a clip that names one. Not a runtime switch: `switching` stays off.
    clip_open: Option<(String, Arc<OpenSource>)>,
    /// See `Output::layout_changes`.
    layout_changes: bool,
    /// Seconds of coded bytes a fetcher reads ahead.
    prefetch_s: u64,
    appsrc: gst::glib::WeakRef<gst_app::AppSrc>,
    /// The audio output (`attach_audio`), when the block has one: the
    /// segments' audio is decoded and an audio buffer goes out per tick.
    audio_appsrc: OnceLock<gst::glib::WeakRef<gst_app::AppSrc>>,
    /// The track pads (`attach_audio_tracks`), pad `k` for track `k`.
    track_appsrcs: OnceLock<Vec<gst::glib::WeakRef<gst_app::AppSrc>>>,
    caps: Mutex<Option<gst::Caps>>,
    decoder: &'static str,
    /// The memory frames are decoded into, chosen once for all workers.
    memory: OnceLock<FrameMemory>,
    /// Whose threads the decode pipelines' are: the block's, in its flow.
    threads: PipelineThreads,
    workers: usize,
    /// Decoded window around the cursor, in its direction of travel.
    decode_behind_ns: i64,
    decode_ahead_ns: i64,
    /// Most bytes of decoded frames to hold.
    default_decoded_budget: u64,
    /// Bytes of decoded pictures held for transitions, or of an old lane
    /// waiting to be freed, part of the budget.
    transition_bytes: Arc<AtomicU64>,
    /// What the player holds, for the log (see [`holding`]).
    holding: Holding,
    /// How often playback has ended and the workers were asked to close
    /// their decoders (see `ended`).
    decoder_closes: AtomicU64,
    /// The one release thread, made when there is first something to free
    /// (see [`release`]).
    releaser: Mutex<release::Release>,
    /// Output frame rate; `None` = the source's own rate.
    output_rate: Option<(u32, u32)>,
    /// Offline: the clips to play back to back, once, on the frame counter.
    /// Empty = live, on the flow clock.
    clips: Vec<ExportClip>,
    /// Diagnostics only (STROM_REPLAY_BITSTRIP=1): read the spike test
    /// material's bitstrip and the burned-in time of pushed frames, see
    /// [`ReplayPlayer::check_picture`].
    read_strip: bool,
    started: AtomicBool,
    stop: Arc<AtomicBool>,
    /// The last queued clip a lane was prepared for (see
    /// `prepare_queued`): each clip is prepared once.
    prepared: AtomicU64,
}

impl ReplayPlayer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        block_id: &str,
        source: Arc<dyn SourceIndex>,
        timeline: Arc<ReplayTimeline>,
        appsrc: &gst_app::AppSrc,
        cache_ahead_s: u64,
        prefetch_s: u64,
        output: Output,
        threads: PipelineThreads,
    ) -> Arc<Self> {
        let Output {
            rate: output_rate,
            clips,
            config,
            switching,
            layout_changes,
        } = output;
        let ident = SourceIdent {
            source: config.source.clone(),
            source_id: config.source_id.clone(),
            store: config.store.clone(),
        };
        let stats = Arc::new(PlayerStats::with_config(block_id, config));
        if let Some((n, d)) = output_rate {
            stats.set_output_rate(n, d);
        }
        let holding = Holding::default();
        let stored = Arc::clone(&holding.stored);
        stats.set_picture_count(Box::new(move || stored.figures()));
        timeline.register_player(&stats);
        if !clips.is_empty() {
            timeline.use_counter();
        }
        let decoder = pick_decoder();
        stats.set_decoder(decoder, DECODE_WORKERS);
        info!("Replay player {}: decoder {}", block_id, decoder);
        let prefetch_s = prefetch_s
            .max(cache_ahead_s.min(MAX_DECODE_AHEAD_S) + 2)
            .min(NetworkBuffer::MAX_READ_AHEAD_S);
        let fetcher = Fetcher::new(
            block_id,
            source,
            Arc::clone(&timeline),
            Arc::clone(&stats),
            prefetch_s,
        );
        let (uri, switching, clip_open) = match switching {
            Some((uri, open)) if clips.is_empty() => (Some(uri), Some(open), None),
            // An export does not switch at runtime: each clip plays from its
            // own source, or the player's.
            Some(base) => (None, None, Some(base)),
            None => (None, None, None),
        };
        let player = Arc::new(Self {
            block_id: block_id.to_string(),
            lanes: Mutex::new(Lanes {
                current: Lane::new(fetcher, uri, ident, None, 0, false),
                pending: None,
            }),
            switching,
            clip_open,
            layout_changes,
            prefetch_s,
            timeline,
            stats,
            appsrc: appsrc.downgrade(),
            audio_appsrc: OnceLock::new(),
            track_appsrcs: OnceLock::new(),
            caps: Mutex::new(None),
            decoder,
            memory: OnceLock::new(),
            threads,
            workers: DECODE_WORKERS,
            decode_behind_ns: 2 * S,
            decode_ahead_ns: cache_ahead_s.clamp(1, MAX_DECODE_AHEAD_S) as i64 * S,
            default_decoded_budget: strom_types::env::var_opt("STROM_REPLAY_DECODED_MB")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|mb| *mb > 0)
                .unwrap_or(DEFAULT_DECODED_BUDGET_MB)
                .saturating_mul(1 << 20),
            transition_bytes: Arc::default(),
            holding,
            decoder_closes: AtomicU64::new(0),
            releaser: Mutex::default(),
            output_rate,
            clips,
            read_strip: strom_types::env::var_opt("STROM_REPLAY_BITSTRIP")
                .is_some_and(|v| v == "1" || v == "true"),
            started: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
            prepared: AtomicU64::new(0),
        });
        player
            .stats
            .set_default_decoded_budget(player.default_decoded_budget);
        player.note_lane(&player.current());
        if player.switching.is_some() {
            let control: Weak<dyn SourceControl> = Arc::downgrade(&player) as Weak<ReplayPlayer>;
            player.stats.set_control(control);
        }
        player
    }

    /// Let the player's CUDA decoders share a context with those of the other
    /// players of `flow` (#2116). Before `start`.
    pub(super) fn share_cuda_contexts(&self, flow: strom_types::FlowId) {
        self.holding.cuda_contexts.share_in(flow);
    }

    /// Count a lane for the log (see [`holding`]).
    fn note_lane(&self, lane: &Arc<Lane>) {
        self.holding.note_lane(lane);
        #[cfg(test)]
        lane_watch::note(&self.block_id, lane);
    }

    /// Give the player an audio output: before `start`. Without one the
    /// players decodes video only, as it always did.
    pub fn attach_audio(&self, appsrc: &gst_app::AppSrc) {
        self.stats.has_audio.store(true, Ordering::Relaxed);
        if super::decode::audio_available() {
            let _ = self.audio_appsrc.set(appsrc.downgrade());
        } else {
            warn!(
                "Replay {}: no AAC decoder (avdec_aac, aacparse): the audio output stays silent",
                self.block_id
            );
        }
    }

    /// Give the player its track pads: after `attach_audio`, before `start`.
    /// Without an audio output there the pads stay silent too.
    pub fn attach_audio_tracks(&self, appsrcs: &[gst_app::AppSrc]) {
        if self.audio_appsrc.get().is_some() {
            let _ = self
                .track_appsrcs
                .set(appsrcs.iter().map(|a| a.downgrade()).collect());
        }
    }

    /// Start the threads, once, when the flow starts.
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        self.current().spawn();
        let (tx, rx) = mpsc::channel::<DecodeJob>();
        let rx = Arc::new(jobs::JobQueue::new(rx));
        for w in 0..self.workers {
            let pool = self.holding.worker_pool(w);
            let me = Arc::clone(self);
            let rx = Arc::clone(&rx);
            let name = format!("replay-dec-{}-{}", self.block_id, w);
            self.threads
                .spawn_thread(name, move || me.decode_worker(rx, pool))
                .ok();
        }
        let me = Arc::clone(self);
        let name = format!("replay-sched-{}", self.block_id);
        self.threads
            .spawn_thread(name, move || me.scheduler(tx))
            .ok();
        let me = Arc::clone(self);
        let name = format!("replay-tick-{}", self.block_id);
        self.threads
            .spawn_thread(name, move || {
                if me.clips.is_empty() {
                    Arc::clone(&me).tick_loop();
                    // However the loop ended.
                    me.end_release();
                } else {
                    me.offline_loop()
                }
            })
            .ok();
    }

    fn alive(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }

    /// Stop the player's threads and every lane's fetcher.
    fn halt(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let lanes = lock(&self.lanes);
        lanes.current.halt();
        if let Some(p) = &lanes.pending {
            p.halt();
        }
    }

    /// The lane shown.
    fn current(&self) -> Arc<Lane> {
        Arc::clone(&lock_waits::lock(Waited::Lanes, &self.lanes).current)
    }

    /// The lane shown, and the one being switched to.
    fn lanes(&self) -> (Arc<Lane>, Option<Arc<Lane>>) {
        let l = lock_waits::lock(Waited::Lanes, &self.lanes);
        (Arc::clone(&l.current), l.pending.clone())
    }

    fn is_current(&self, lane: &Arc<Lane>) -> bool {
        Arc::ptr_eq(&lock(&self.lanes).current, lane)
    }

    /// Stop the player for good (its flow stopped or was torn down): every
    /// thread winds down on its own (a decode within its timeout, the fetcher
    /// at once, the others within one loop), and the player leaves its
    /// group, so the group's next run starts from a clean state.
    pub fn shutdown(&self) {
        if !self.stop.load(Ordering::SeqCst) {
            debug!("Replay {}: shutting down", self.block_id);
        }
        self.halt();
        self.timeline.unregister_player(&self.stats);
    }

    // --- decoding -----------------------------------------------------------

    fn decode_worker(self: Arc<Self>, rx: Arc<jobs::JobQueue<DecodeJob>>, pool: WorkerPool) {
        // One long-lived decoder per worker, kept across segments.
        let anchor = self.appsrc.upgrade().map(|a| a.upcast::<gst::Element>());
        let mut decoder =
            SegmentDecoder::with_memory(self.decoder, self.frame_memory(), anchor.as_ref())
                .with_threads(self.threads.clone())
                .with_pool_count(pool.clone())
                .with_cuda_count(self.holding.cuda_contexts.clone());
        drop(anchor);
        // Counts this worker's decoder while it has one open.
        let mut open: Option<OpenDecoder> = None;
        let mut closes = 0;
        let mut idle = IdleClose::default();
        while self.alive() {
            let asked = self.decoder_closes.load(Ordering::Acquire);
            if asked != closes {
                closes = asked;
                self.close_ended_decoder(&mut decoder, &mut open);
            }
            let (lane, seg) = match jobs::next_job(&rx) {
                Ok(j) => j,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.close_if_idle(&mut idle, &pool, &mut decoder, &mut open);
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            idle = IdleClose::default();
            let started = Instant::now();
            lane.decode_started(seg.start_ns, started);
            match self.decode_one(&lane, &seg, &mut decoder) {
                Ok(()) => lock(&lane.failed).succeed(&seg.start_ns),
                Err(e) => {
                    lane.stats().note_decode(DecodeRecord {
                        start_ns: seg.start_ns,
                        end_ns: seg.end_ns,
                        ms: started.elapsed().as_millis() as u64,
                        decoded: 0,
                        frames: 0,
                        error: Some(e.clone()),
                    });
                    let attempts = lock(&lane.failed).fail(seg.start_ns, Instant::now());
                    if worth_warning(attempts) {
                        warn!(
                            "Replay {}: segment {} not decoded (attempt {}): {}",
                            self.block_id, seg.object_id, attempts, e
                        );
                    } else {
                        debug!(
                            "Replay {}: segment {} not decoded (attempt {}): {}",
                            self.block_id, seg.object_id, attempts, e
                        );
                    }
                }
            }
            open = decoder.is_open().then(|| {
                open.take()
                    .unwrap_or_else(|| OpenDecoder::new(&self.holding.worker_decoders))
            });
            lane.decode_ended(seg.start_ns, Instant::now());
        }
    }

    /// The memory to decode into: chosen the first time from the decoder and
    /// what the flow takes from the output (see `choose_memory`).
    fn frame_memory(&self) -> FrameMemory {
        *self.memory.get_or_init(|| {
            let pad = self.appsrc.upgrade().and_then(|a| a.static_pad("src"));
            let memory = choose_memory(self.decoder, pad.as_ref());
            info!(
                "Replay {}: frames in {} memory ({})",
                self.block_id,
                memory.name(),
                self.decoder
            );
            // The diagnostics show where the frames are kept.
            self.stats.set_decoder(
                &format!("{} ({})", self.decoder, memory.name()),
                self.workers,
            );
            memory
        })
    }

    /// Decode one segment into the frame store. An error means the segment
    /// gave no usable frames; it is retried later with backoff.
    fn decode_one(
        &self,
        lane: &Arc<Lane>,
        seg: &Segment,
        decoder: &mut SegmentDecoder,
    ) -> Result<(), String> {
        // Evicted meanwhile: nothing to do, it is sent again when refetched.
        let Some(bytes) = lane.store().bytes(seg.start_ns) else {
            return Ok(());
        };
        let stats = lane.stats();
        let info = lane.store().info();
        let container = info.as_ref().and_then(|i| i.container.clone());
        let audio_ids = info.and_then(|i| i.audio_ids);
        let started = Instant::now();
        let audio_bytes = self.audio_appsrc.get().map(|_| Arc::clone(&bytes));
        let has_audio_output = audio_bytes.is_some();
        // The audio is demuxed in the same pass as the video, when the block
        // has an audio output.
        let timeout = decode_timeout(seg.duration_ns());
        let (result, demuxed_audio) = if has_audio_output {
            decoder.decode_with_audio(bytes, container.as_deref(), timeout, audio_ids.clone())
        } else {
            (decoder.decode(bytes, container.as_deref(), timeout), None)
        };
        let ms = started.elapsed().as_millis() as u64;
        let decoded = match result {
            Ok(d) => d,
            // Every segment would fail the same way: the lane cannot be
            // played (the output fails the flow with it; a switch to it gives
            // up).
            Err(DecodeError::Unsupported(e)) => {
                lock(&lane.error).get_or_insert_with(|| {
                    warn!("Replay {}: source cannot be played: {}", self.block_id, e);
                    e.clone()
                });
                return Err(e);
            }
            Err(DecodeError::Failed(e)) => return Err(e),
        };
        // No frame rate from the index: take it from the stream, its caps or
        // else its timestamps (an SPS without timing, e.g. VideoToolbox).
        let grid = stats.grid().or_else(|| {
            let (n, d) = caps_frame_rate(&decoded.caps).or_else(|| {
                let est = estimate_frame_rate(decoded.frames.iter().map(|(pts, _)| *pts));
                if let Some((n, d)) = est {
                    info!(
                        "Replay {}: no frame rate in the index or the stream's caps, \
                         {}/{} estimated from the timestamps of segment {}",
                        self.block_id, n, d, seg.object_id
                    );
                }
                est
            })?;
            stats.init_grid(n, d, seg.first_sample_tai())
        });
        let Some(grid) = grid else {
            if !stats.frame_rate_missing.swap(true, Ordering::Relaxed) {
                warn!(
                    "Replay {}: the source has no frame rate: none in the index, the \
                     stream's caps or the timestamps of segment {} ({} frames); nothing \
                     can be shown",
                    self.block_id,
                    seg.object_id,
                    decoded.frames.len()
                );
            }
            return Err("no frame rate: none in the index or the stream".into());
        };
        stats.frame_rate_missing.store(false, Ordering::Relaxed);
        let n_decoded = decoded.frames.len();
        let origin = origin_pts(&decoded.frames, decoded.first_pts);
        let frames = map_to_grid(seg, &grid, decoded.frames, decoded.first_pts);
        if frames.is_empty() {
            return Err(format!(
                "none of {} decoded frames fall inside the segment's timerange",
                n_decoded
            ));
        }
        let n_frames = frames.len();
        let expected = ((seg.end_ns - seg.start_ns) as f64 / grid.frame_ns()).round() as usize;
        if frames.len() != expected {
            let first = frames[0].0;
            let offset = |t: i64| ((t - first) as f64 / grid.frame_ns()).round() as i64;
            let have: HashSet<i64> = frames.iter().map(|f| offset(f.0)).collect();
            let missing: Vec<i64> = (0..expected as i64).filter(|k| !have.contains(k)).collect();
            warn!(
                "Replay {}: segment {} gave {} frames ({} decoded), timerange holds {}, \
                 missing offsets {:?}",
                self.block_id,
                seg.object_id,
                frames.len(),
                n_decoded,
                expected,
                missing
            );
        }
        debug!(
            "Replay {}: segment {} decoded in {} ms",
            self.block_id, seg.object_id, ms
        );
        {
            // A source may change layout over time (a flow written scaled,
            // then at its own size): each segment keeps the layout it decoded
            // to, and the output follows the frame shown (see `run_output`).
            let mut lane_caps = lock(&lane.caps);
            if lane_caps.is_none() {
                *lane_caps = Some(decoded.caps.clone());
            }
            // The output starts in the first layout decoded.
            let mut caps = lock(&self.caps);
            match caps.as_ref() {
                // Without `layout_changes` the output caps are those of the
                // first decoded segment, and a segment in another layout would
                // go out under the wrong caps.
                Some(out) if refuses_layout(self.layout_changes, out, &decoded.caps) => {
                    let e = format!(
                        "decoded as {}, the output is {}; not shown",
                        decoded.caps, out
                    );
                    // A source switched to that cannot go out: the switch
                    // gives up, instead of holding the last picture until
                    // it times out.
                    drop(caps);
                    drop(lane_caps);
                    if !self.is_current(lane) {
                        *lock(&lane.error) = Some(e.clone());
                    }
                    return Err(e);
                }
                Some(_) => {}
                None => *caps = Some(decoded.caps.clone()),
            }
        }
        #[cfg(test)]
        let frames = {
            let mut frames = frames;
            let pictures = frames.iter_mut().map(|f| &mut f.1);
            slow_release::apply_decoded(&self.block_id, pictures);
            frames
        };
        // The picture first: it is stored and announced before any audio is
        // decoded, so audio that is slow or hangs in its decode (up to the
        // decode timeout) delays no picture. Its demux is in the video's
        // pass: if that pass hangs on audio, the picture waits for its
        // timeout and is then demuxed alone.
        let mut picture_bytes = 0u64;
        if let (Some(lo), Some(hi)) = (frames.first().map(|f| f.0), frames.last().map(|f| f.0)) {
            picture_bytes = frames.iter().map(|(_, b)| b.size() as u64).sum::<u64>();
            // Stored with the picture, before this segment's audio is
            // decoded: the next one may be on the other worker already.
            let tail = demuxed_audio.as_ref().map(|a| preroll_tail(&a.tracks));
            let tail_bytes = tail
                .iter()
                .flatten()
                .flatten()
                .map(|f| f.buffer.size() as u64)
                .sum::<u64>();
            let asked = Instant::now();
            let mut store = lock(&lane.decoded);
            let waited = asked.elapsed();
            if seg.duration_ns() > 0 {
                store.bytes_per_s = picture_bytes as f64 * 1e9 / seg.duration_ns() as f64;
            }
            store.segments.insert(
                seg.start_ns,
                DecodedSegment {
                    first: lo,
                    last: hi,
                    bytes: picture_bytes + tail_bytes,
                },
            );
            match tail {
                Some(t) => store.tails.insert(seg.start_ns, t),
                None => store.tails.remove(&seg.start_ns),
            };
            store.layouts.insert(seg.start_ns, decoded.caps.clone());
            if store.stub == Some(seg.start_ns) {
                store.stub = None;
            }
            let (before, added) = (store.frames.len(), frames.len());
            store.frames.extend(frames);
            // A picture stored at the same time already is dropped here,
            // under the lock.
            let replaced = before + added - store.frames.len();
            lane.frame_ready.notify_all();
            drop(store);
            let (on, od) = self.stats.output_rate().unwrap_or((25, 1));
            if waited > Duration::from_secs_f64(f64::from(od) / f64::from(on)) {
                info!(
                    "Replay {}: storing decoded pictures waited {} ms for the lock, \
                     {} stored picture(s) replaced",
                    self.block_id,
                    waited.as_millis(),
                    replaced
                );
            }
        }
        // The audio of the same segment, after the picture: audio that cannot
        // be decoded leaves the segment without sound, never without its
        // picture. It joins the segment's bytes, and is dropped if the segment
        // was evicted meanwhile.
        if picture_bytes > 0 {
            let mut tracks_found = 0;
            if let (Some(b), Some(o)) = (audio_bytes, origin) {
                let clips = self.decode_audio_clips(
                    lane,
                    seg,
                    b,
                    container.as_deref(),
                    audio_ids.as_ref(),
                    o,
                    demuxed_audio,
                    preroll_of(lane, seg),
                );
                if !clips.is_empty() {
                    let mut store = lock(&lane.decoded);
                    if let Some(d) = store.segments.get_mut(&seg.start_ns) {
                        d.bytes += clips.iter().map(AudioClip::bytes).sum::<u64>();
                        let total = d.bytes;
                        let found = clips.iter().map(|c| c.track + 1).max().unwrap_or(0);
                        tracks_found = found;
                        store.audio.replace_seg(seg.start_ns, clips);
                        stats.note_audio_tracks(found);
                        if let Some(ids) = &audio_ids {
                            stats.note_audio_labels(ids);
                        }
                        if seg.duration_ns() > 0 {
                            store.bytes_per_s = total as f64 * 1e9 / seg.duration_ns() as f64;
                        }
                    }
                }
            }
            // The audio of this segment is as complete as it will get: an
            // offline export waits for this before it cuts audio from it.
            if has_audio_output {
                let mut store = lock(&lane.decoded);
                if store.segments.contains_key(&seg.start_ns) {
                    store.audio_done.insert(seg.start_ns, tracks_found);
                    lane.frame_ready.notify_all();
                }
            }
        }
        stats.note_decode(DecodeRecord {
            start_ns: seg.start_ns,
            end_ns: seg.end_ns,
            ms,
            decoded: n_decoded,
            frames: n_frames,
            error: None,
        });
        Ok(())
    }

    /// The audio of `seg` as one clip per track on the timeline, decoded from
    /// the same bytes as its picture; none when the segment has no audio or it
    /// did not decode (the reason is logged at debug level). `origin` is the
    /// PTS the segment's picture times start from, `demuxed` its audio when
    /// it came with the picture (else it is demuxed from `bytes` here),
    /// `previous` what the preroll comes from (see [`preroll_of`]).
    #[allow(clippy::too_many_arguments)]
    fn decode_audio_clips(
        &self,
        lane: &Arc<Lane>,
        seg: &Segment,
        bytes: Arc<Vec<u8>>,
        container: Option<&str>,
        ids: Option<&Arc<super::track_ids::TrackIds>>,
        origin: u64,
        demuxed: Option<DemuxedAudio>,
        previous: Option<Preroll>,
    ) -> Vec<AudioClip> {
        let timeout = decode_timeout(seg.duration_ns());
        let fail = |e: DecodeError| {
            debug!(
                "Replay {}: segment {} has no audio: {}",
                self.block_id, seg.object_id, e
            );
        };
        let demuxed = demuxed.map_or_else(
            || super::decode::demux_audio(bytes, container, timeout, &self.threads, ids.cloned()),
            Ok,
        );
        let demuxed = match demuxed {
            Ok(d) if !d.tracks.is_empty() => d,
            Ok(_) => return Vec::new(),
            Err(e) => {
                fail(e);
                return Vec::new();
            }
        };
        if (ids.is_none() || demuxed.unmatched > 0)
            && !lane.audio_ids_logged.swap(true, Ordering::Relaxed)
        {
            info!(
                "Replay {}: the audio tracks of this source are numbered by the demuxer's pad \
                 order ({})",
                self.block_id,
                if ids.is_none() {
                    "the source does not name its audio tracks by PID"
                } else {
                    "a pad has a PID that no member of the flow has"
                }
            );
        }
        if demuxed.discarded > 0 && !lane.audio_discard_logged.swap(true, Ordering::Relaxed) {
            info!(
                "Replay {}: the source has more than {} audio tracks; the {} beyond are discarded",
                self.block_id,
                audio::MAX_TRACKS,
                demuxed.discarded
            );
        }
        let frames = demuxed.tracks;
        // The end of the segment before it: the decoder's overlap.
        let preroll = match previous {
            Some(Preroll::Tail(tail)) => tail,
            Some(Preroll::Object(b)) => {
                super::decode::demux_audio(b, container, timeout, &self.threads, ids.cloned())
                    .map(|d| preroll_tail(&d.tracks))
                    .unwrap_or_default()
            }
            None => Vec::new(),
        };
        let pieces = match super::decode::decode_audio(&preroll, &frames, timeout, &self.threads) {
            Ok(p) => p,
            Err(e) => {
                fail(e);
                return Vec::new();
            }
        };
        let base = seg.first_sample_tai();
        // A little beyond the segment: its last AAC frame may end after it.
        const BEYOND: i64 = 25_000_000;
        let pieces: Vec<audio::TrackPieces> = pieces
            .into_iter()
            .map(|track| {
                track
                    .into_iter()
                    .map(|(pts, d)| (base.saturating_add(pts.saturating_sub(origin as i64)), d))
                    .collect()
            })
            .collect();
        let clips = audio::assemble_tracks(
            seg.start_ns,
            &pieces,
            seg.start_ns - BEYOND,
            seg.end_ns + BEYOND,
        );
        audio_tracks::note_extra_tracks(
            &self.block_id,
            &lane.extra_tracks_logged,
            self.track_appsrcs.get().map_or(0, Vec::len),
            &clips,
        );
        for c in &clips {
            debug!(
                "Replay {}: segment {} audio track {}: {} bytes",
                self.block_id,
                seg.object_id,
                c.track,
                c.bytes()
            );
        }
        clips
    }

    /// The decoded budget now, bytes: the `decoded_budget` command's, else
    /// the default.
    fn decoded_budget(&self) -> u64 {
        self.stats.decoded_budget_or(self.default_decoded_budget)
    }

    /// Each of `lanes` lanes' share of the decoded budget, less what
    /// transitions hold.
    fn lane_budget(&self, lanes: usize) -> u64 {
        let held = self.transition_bytes.load(Ordering::Relaxed);
        self.default_decoded_budget.saturating_sub(held) / lanes as u64
    }

    fn scheduler(self: Arc<Self>, tx: mpsc::Sender<DecodeJob>) {
        let mut idle = IdleEdge::default();
        let mut ended = ended::EndedWindow::default();
        while self.alive() {
            // Playback only: an export says what it holds when it stops.
            let busy = self.holding.busy.load(Ordering::Acquire);
            if self.clips.is_empty() && idle.due(busy, Instant::now()) {
                self.log_holding("idle");
            }
            self.prepare_queued();
            let (current, pending) = self.lanes();
            if self.rest_if_ended(&mut ended, &current, pending.is_some()) {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            // The source switched to first: it is what the picture waits
            // for. Two sources share the budget.
            let lanes: Vec<Arc<Lane>> = pending.into_iter().chain([current]).collect();
            let budget = self.lane_budget(lanes.len());
            if let Some((cursor, speed)) = self.timeline.cursor_now() {
                for lane in &lanes {
                    let busy: usize = lanes.iter().map(|l| lock(&l.inflight).len()).sum();
                    // A queued clip's lane: at its in point, forward.
                    let (at, v) = lane.fetcher.aim().map_or((cursor, speed), |t| (t, 1.0));
                    if !self.schedule(lane, &tx, at, v, budget, busy) {
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Keep `lane`'s segments around the group cursor `group_cursor`
    /// decoded, within `budget` bytes, and evict the rest. `busy` decodes
    /// are in flight over all lanes. `false` when the workers are gone.
    fn schedule(
        &self,
        lane: &Arc<Lane>,
        tx: &mpsc::Sender<DecodeJob>,
        group_cursor: i64,
        speed: f64,
        budget: u64,
        busy: usize,
    ) -> bool {
        let stats = lane.stats();
        // The group's cursor, in this source's own time.
        let cursor = group_cursor.saturating_sub(stats.offset_ns());
        let forward = speed >= 0.0;
        let (lo, hi) = if forward {
            (
                cursor - self.decode_behind_ns,
                cursor + self.decode_ahead_ns,
            )
        } else {
            (
                cursor - self.decode_ahead_ns,
                cursor + self.decode_behind_ns,
            )
        };
        let store = lane.store();
        let mut near = by_urgency(&store.segments_in(lo, hi), cursor, forward);
        // In a hole, the segment before it holds the picture: most
        // urgent, however far behind it ends.
        if let Some(h) = store.hold().filter(|h| h.holds(cursor)) {
            near.retain(|s| s.start_ns != h.seg.start_ns);
            near.insert(0, h.seg);
        }
        // The most urgent segments whose frames fit the memory budget.
        let mut wanted = {
            let decoded = lock(&lane.decoded);
            within_budget(&near, |s| decoded.size_of(s), budget, MIN_DECODED_SEGMENTS)
        };
        // A looping cue wraps to its In point: keep the segments there
        // decoded, so the wrap does not wait for a decode.
        if let Some(r) = self
            .timeline
            .cue()
            .filter(|r| r.end_action == super::timeline::EndAction::Loop)
        {
            let head = r.start.saturating_sub(stats.offset_ns());
            pin_loop_head(&mut wanted, store.segments_in(head, head + LOOP_HEAD_NS));
        }
        {
            let decoded = lock(&lane.decoded);
            let mut inflight = lock(&lane.inflight);
            let mut failed = lock(&lane.failed);
            let keys: HashSet<i64> = near.iter().map(|s| s.start_ns).collect();
            failed.retain(|k| keys.contains(k));
            // The workers are shared: the other lanes' decodes count.
            let others = busy.saturating_sub(inflight.len());
            let jobs = pick_decodes(
                &wanted,
                |k| decoded.is_decoded(k) || store.bytes(k).is_none(),
                &mut inflight,
                &failed,
                self.workers.saturating_sub(others),
                Instant::now(),
            );
            for s in jobs {
                if tx.send((Arc::clone(lane), s)).is_err() {
                    return false;
                }
            }
        }
        let keep: HashSet<i64> = wanted.iter().map(|s| s.start_ns).collect();
        // Frees the evicted frames after the lock is released, so a
        // large eviction does not hold up the output tick.
        let doomed = {
            let mut decoded = lock(&lane.decoded);
            let doomed = decoded.evict_except(&keep);
            stats
                .cached_segments
                .store(decoded.segments.len() as u64, Ordering::Relaxed);
            doomed
        };
        drop(doomed);
        true
    }

    fn frame_holding(&self, t: i64, period_ns: i64) -> Option<(i64, gst::Buffer)> {
        let lane = self.current();
        let decoded = lock_waits::lock(Waited::Decoded, &lane.decoded);
        frame_holding(&decoded.frames, t, period_ns)
    }

    /// In a hole of the recording at `t`: the hole and the last frame before
    /// it (once its segment is decoded), as when play runs into the hole.
    fn held_frame(&self, t: i64) -> Option<((i64, i64), Option<TaiFrame>)> {
        let lane = self.current();
        let h = lane.store().hold().filter(|h| h.holds(t))?;
        let decoded = lock_waits::lock(Waited::Decoded, &lane.decoded);
        let frame = held_in(&decoded, &h.seg);
        Some((h.hole, frame))
    }

    // --- output -------------------------------------------------------------

    /// Make `picture` the one shown, on the output tick, which must not free
    /// the one before (#1865, #2096): when the tick holds its only reference
    /// it goes to the release thread, counted in the decoded budget until
    /// freed. While something else holds it, the drop here frees nothing.
    /// `true` when it was handed over.
    fn keep_shown(&self, last: &mut Option<TaiFrame>, picture: TaiFrame) -> bool {
        let Some((_, mut old)) = last.replace(picture) else {
            return false;
        };
        // Writable: this is the only reference.
        if old.get_mut().is_none() {
            return false;
        }
        let counted = release::Counted::new(&self.transition_bytes, old.size() as u64);
        // In this order: the picture is freed before it is uncounted.
        self.hand_over(vec![Box::new(old), Box::new(counted)]);
        true
    }

    /// Log the end of a standstill and, when ticks of it had no decoded
    /// frame, what the lane was doing for `missed`, the latest such time.
    fn say_stood(&self, s: &stall::Stood, speed: f64, missed: Option<i64>) {
        let lane = missed
            .filter(|_| s.misses > 0)
            .map_or_else(String::new, |t| {
                format!("; {}", self.current().doing(t, Instant::now()))
            });
        info!(
            "Replay {}: the same picture went out for {} ms at {}x, {} tick(s) of it \
             without a decoded frame{}",
            self.block_id,
            s.ns / 1_000_000,
            speed,
            s.misses,
            lane
        );
    }

    fn tick_loop(self: Arc<Self>) {
        // Wait for the flow to play and for the first frames to exist.
        let (appsrc, clock, mut base, mut grid) = loop {
            if !self.alive() {
                return;
            }
            let Some(appsrc) = self.appsrc.upgrade() else {
                self.halt();
                return;
            };
            // A source replay cannot decode: fail the flow with an error
            // naming the codec or container, rather than a flow that runs
            // and never shows a picture. Posted once the block is in its
            // flow's pipeline, so the error reaches the flow's bus.
            if let Some(why) = self.current().error() {
                if appsrc.parent().is_some() {
                    gst::element_error!(
                        appsrc,
                        gst::StreamError::CodecNotFound,
                        (
                            "Replay {}: the source cannot be played: {}",
                            self.block_id,
                            why
                        )
                    );
                    self.halt();
                    return;
                }
            }
            let has_caps = lock(&self.caps).is_some();
            if appsrc.current_state() == gst::State::Playing {
                if let (Some(clock), Some(base)) = (appsrc.clock(), appsrc.base_time()) {
                    // The group's "now" exists as soon as the flow plays, so
                    // the cursor (and prefetch) can start before any decode.
                    self.timeline.set_clock_source(appsrc.upcast_ref());
                    // A source switched to before the first picture.
                    let c = self.timeline.cursor_item_now();
                    self.settle_switch(c.map(|c| c.0), c.map_or(0, |c| c.1));
                    if let (true, Some(grid)) = (has_caps, self.stats.grid()) {
                        break (appsrc, clock, base, grid);
                    }
                }
            }
            drop(appsrc);
            std::thread::sleep(Duration::from_millis(10));
        };

        // Output rate: as configured, else the source's own rate.
        let (on, od_) = self.output_rate.unwrap_or((grid.fps_n, grid.fps_d));
        self.stats.set_output_rate(on, od_);
        let mut caps = lock(&self.caps).clone().expect("caps checked above");
        caps.make_mut()
            .set("framerate", gst::Fraction::new(on as i32, od_ as i32));
        let mut video_info = gst_video::VideoInfo::from_caps(&caps).ok();
        appsrc.set_caps(Some(&caps));
        let mut out_caps = caps.clone();
        // The layout of the clip's own picture: the output's, except during
        // a transition between two picture sizes.
        let mut clip_caps = caps.clone();
        info!(
            "Replay {}: output running, source {}/{} fps, caps {}",
            self.block_id, grid.fps_n, grid.fps_d, caps
        );
        let weak = appsrc.downgrade();
        drop(appsrc);
        let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
        // The audio output, if the block has one: one buffer per tick.
        let mut audio_out = self.audio_appsrc.get().and_then(|w| w.upgrade()).map(|a| {
            a.set_caps(Some(&audio_caps()));
            (a.downgrade(), AudioOut::new())
        });
        let mut track_out = self.track_appsrcs.get().map(|a| TrackOutputs::new(a));
        // The clips' transitions and fades.
        let mut transitions = live_transitions::LiveTransitions::default();
        let mut picture = live_video::LiveVideo::default();
        // For the log: how long one picture has been going out (#1865).
        let mut stall = stall::Stall::default();
        // For the log: when a slow tick was last reported.
        let mut slow_tick_logged = None;
        // For the log: the latest time, in the source's own time, that no
        // decoded frame held.
        let mut last_miss = None;

        // Output tick period.
        let fd = 1e9 * od_ as f64 / on as f64;
        let now_rt = |base: gst::ClockTime| clock.time().nseconds() as i64 - base.nseconds() as i64;
        // Ticks from running time 0 on: a PTS is never negative.
        let mut k = ((now_rt(base) as f64 / fd).ceil() as i64).max(0);
        // Shown TAI and buffer of the last picture.
        let mut last: Option<(i64, gst::Buffer)> = None;
        // The layout of that picture's source.
        let mut last_caps: Option<gst::Caps> = None;
        let mut last_hit: Option<i64> = None;
        let mut period_ns = grid.frame_ns().ceil() as i64;

        while self.alive() {
            let Some(appsrc) = weak.upgrade() else {
                break;
            };
            match appsrc.current_state() {
                gst::State::Null => break,
                gst::State::Playing => {}
                // Paused (or on its way down): a live source pushes nothing.
                // Pushed now, the pictures would queue, with running times
                // the flow goes back on when it plays again.
                _ => {
                    drop(appsrc);
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            }
            // The base time changes when the flow goes PAUSED -> PLAYING:
            // read it each tick, as the timeline's "now" does.
            if let Some(b) = appsrc.base_time() {
                if b != base {
                    // Running time resumes where the flow paused: the ticks
                    // go on from there. The group moves onto the new base
                    // before this player asks it for a time on it.
                    base = b;
                    self.timeline.observe_base();
                    k = ((now_rt(base) as f64 / fd).ceil() as i64).max(0);
                }
            }
            drop(appsrc);
            let rt = tick_rt(k, on, od_);
            let id =
                clock.new_single_shot_id(base + gst::ClockTime::from_nseconds(rt.max(0) as u64));
            let _ = id.wait();

            let Some(appsrc) = weak.upgrade() else {
                break;
            };
            match appsrc.current_state() {
                gst::State::Null => break,
                gst::State::Playing => {}
                // Paused while waiting: the top of the loop waits it out.
                _ => continue,
            }
            // Woke up late: skip to the current tick instead of bursting.
            let now = now_rt(base);
            if now > rt + 2 * fd as i64 {
                self.stats.late_ticks.fetch_add(1, Ordering::Relaxed);
                // Long enough to be seen: nothing went out meanwhile.
                if now - rt >= stall::SEEN_NS {
                    info!(
                        "Replay {}: the output tick ran {} ms late",
                        self.block_id,
                        (now - rt) / 1_000_000
                    );
                }
                k = ((now as f64 / fd).ceil() as i64).max(0);
                continue;
            }
            let mut times = tick_times::TickTimes::start();

            // The group's time at this tick, and this angle's frame for it.
            // And the queued clip that plays then (0: none), and the audio
            // tracks heard then.
            let (want_group, item, speed, heard_tracks) = self
                .timeline
                .cursor_tick(rt)
                .map_or((None, 0, 0.0, audio::TrackMask::ALL), |(t, i, s, m)| {
                    (Some(t), i, s, m)
                });
            if let Some(t) = want_group {
                self.stats.wanted_tai.store(t, Ordering::Relaxed);
            }
            times.steps.timeline = times.lap();
            // Switching source: the last picture holds until the new source
            // has the one for this time; from then on it is the source shown,
            // with its own grid and trim.
            let switching = match self.settle_switch(want_group, item) {
                Settle::Waiting => true,
                Settle::Committed(handed_over) => {
                    times.commit = Some(handed_over);
                    if let Some(g) = self.stats.grid() {
                        grid = g;
                        period_ns = grid.frame_ns().ceil() as i64;
                    }
                    last_hit = None;
                    false
                }
                Settle::None => false,
            };
            times.steps.switch = times.lap();
            // The group's time at this tick, in this source's own time.
            let offset = self.stats.offset_ns();
            let want = want_group.map(|t| t.saturating_sub(offset));
            let mut hit = want
                .filter(|_| !switching)
                .and_then(|t| self.frame_holding(t, period_ns).map(|(ft, b)| (ft, t, b)));
            times.steps.pick = times.lap();
            // No frame holds the time: in a hole of the recording, the last
            // frame before it (also right after a seek into the hole).
            let mut gap = None;
            if let (None, Some(t), false) = (&hit, want, switching) {
                if let Some((hole, frame)) = self.held_frame(t) {
                    gap = Some(hole);
                    hit = frame.map(|(ft, b)| (ft, t, b));
                }
            }
            self.stats.set_gap(gap);
            self.stats.note_tick(hit.is_some(), want);
            times.steps.held = times.lap();
            let hit = match hit {
                Some((ft, t, b)) => {
                    let new_picture = last.as_ref().is_none_or(|(lt, _)| *lt != ft);
                    // A held frame is from before the hole, not of the time.
                    if self.read_strip && new_picture && gap.is_none() {
                        if let Some(info) = &video_info {
                            self.check_picture(&b, info, &grid, ft, t);
                        }
                    }
                    let f = grid.nearest_frame(ft);
                    if let Some(lf) = last_hit {
                        let d = (f - lf).abs();
                        if d == 0 {
                            self.stats.repeated_ticks.fetch_add(1, Ordering::Relaxed);
                        } else if d > 1 {
                            self.stats
                                .skipped_frames
                                .fetch_add(d as u64 - 1, Ordering::Relaxed);
                        }
                    }
                    last_hit = Some(f);
                    times.steps.checks = times.lap();
                    times.handed_over = usize::from(self.keep_shown(&mut last, (ft, b)));
                    times.steps.last_picture = times.lap();
                    let cur = self.current();
                    last_caps = lock_waits::lock(Waited::Decoded, &cur.decoded)
                        .caps_at(ft)
                        .or_else(|| lock(&cur.caps).clone());
                    times.steps.caps = times.lap();
                    self.stats.shown_frame.store(f, Ordering::Relaxed);
                    self.stats.shown_tai.store(ft, Ordering::Relaxed);
                    Some(t)
                }
                None => {
                    if !switching {
                        self.stats.misses.fetch_add(1, Ordering::Relaxed);
                        last_miss = want;
                    }
                    None
                }
            };
            let shown = last.as_ref().map(|(ft, _)| *ft);
            let misses = self.stats.misses.load(Ordering::Relaxed);
            if let Some(s) = stall.tick(rt, shown, speed, misses) {
                self.say_stood(&s, speed, last_miss);
            }
            times.end_cursor();
            if let Some((aw, ao)) = audio_out.as_mut() {
                // Heard: the group's audio switch is on, forward at exactly
                // 1x, and this player shows its own source (not mid-switch).
                let active = self.timeline.audio_on()
                    && !switching
                    && (speed - 1.0).abs() < 1e-9
                    && want.is_some();
                if let Some(a) = aw.upgrade() {
                    let line = want_group.zip(self.timeline.audio_line(rt));
                    if let Some((tai, line)) = line {
                        transitions.tick(
                            &self,
                            &live_transitions::Tick {
                                rt,
                                rate: (on, od_),
                                tai,
                                speed,
                                seq: item,
                                tracks: heard_tracks,
                                group_tracks: self.timeline.audio_track_mask(),
                                on: self.timeline.audio_on() && !switching,
                                line,
                            },
                        );
                    } else {
                        transitions = Default::default();
                    }
                    let shaper = &mut transitions.shaper;
                    let asked = Want {
                        source_ns: want,
                        active,
                        tracks: heard_tracks,
                    };
                    let (chunk, track_chunks) = {
                        let cur = self.current();
                        let d = lock(&cur.decoded);
                        let tracks = track_out.as_mut().map(|t| {
                            t.router.chunks_shaped(
                                &d.audio,
                                rt,
                                fd as i64,
                                asked,
                                |k, first, samples| shaper.apply_track(k, first, samples),
                            )
                        });
                        let sum =
                            ao.chunk_shaped(&d.audio, rt, fd as i64, asked, |first, samples| {
                                shaper.apply(first, samples)
                            });
                        (sum, tracks)
                    };
                    if let (Some(t), Some(c)) = (&track_out, track_chunks) {
                        t.push(&self.block_id, c);
                    }
                    self.stats
                        .audio_levels
                        .update(chunk.as_ref().map(|c| &c.samples[..]), fd as i64);
                    if let Some(c) = chunk {
                        // A refusal of the audio never stops the picture.
                        if let Err(e) = a.push_buffer(audio_buffer(&c)) {
                            debug!("Replay {}: audio push: {:?}", self.block_id, e);
                        }
                    }
                }
            }
            times.audio = times.lap();
            if let Some((shown_tai, b)) = &last {
                if let Some(c) = last_caps.as_ref().filter(|c| **c != clip_caps) {
                    video_info = gst_video::VideoInfo::from_caps(c).ok();
                    clip_caps = c.clone();
                }
                // The transition or fade of this tick, if any, and the layout
                // its picture is in. `last` keeps the clip's own picture.
                let line = want_group.zip(self.timeline.audio_line(rt));
                let (b, layout) = match line {
                    Some((tai, line)) => picture.apply(
                        &self,
                        &live_video::VideoTick {
                            rt,
                            rate: (on, od_),
                            tai,
                            speed,
                            seq: item,
                            switching,
                            has_picture: hit.is_some(),
                            line,
                        },
                        b,
                        &clip_caps,
                        &out_caps,
                    ),
                    None => {
                        picture.reset(&self);
                        (b.clone(), in_layout(&out_caps, &clip_caps, (on, od_)))
                    }
                };
                times.lap();
                times.picture = picture.times();
                // The source shown is of another size than the output so far
                // (a switch between cameras, or a queued clip of another
                // size): the output goes on in the new layout from this
                // picture, or after the transition that fits the two.
                if !same_layout(&out_caps, &layout) {
                    info!(
                        "Replay {}: output changes layout, {} -> {}",
                        self.block_id, out_caps, layout
                    );
                    appsrc.set_caps(Some(&layout));
                    out_caps = layout;
                }
                let out = out_buffer(&b, rt, fd as i64, *shown_tai, &grid, &tai_caps);
                let pushed = appsrc.push_buffer(out);
                times.push = times.lap();
                if let Some(t) = hit {
                    self.timeline.note_pushed(rt, t.saturating_add(offset));
                }
                if let Err(e) = pushed {
                    debug!("Replay {}: push stopped: {:?}", self.block_id, e);
                    break;
                }
            }
            times.report(&self.block_id, fd, &mut slow_tick_logged);
            k += 1;
        }
        // Hands over what is left. The release thread is ended after this
        // returns, with a deadline; the player's other threads are told to
        // stop first: they do not wait for that.
        self.log_holding("at output stop");
        picture.reset(&self);
        self.halt();
        info!("Replay {}: output stopped", self.block_id);
    }

    /// The offline output: the clips on the frame counter. Tick `k` is the
    /// output frame at running time `k * period`; it waits for its frame to
    /// be decoded (no repeat on a miss), pushes it with backpressure, and
    /// ends the stream when play reaches the last clip's out point. Nothing
    /// waits on the clock, so it runs as fast as fetching, decoding and
    /// downstream allow.
    fn offline_loop(self: Arc<Self>) {
        let started = Instant::now();
        let result = self.run_offline();
        self.log_holding("at output stop");
        for h in self.stats.held_frames() {
            warn!(
                "Replay {}: held {} output frame(s) from TAI {}: the segment at TAI {} gave \
                 fewer frames than its timerange",
                self.block_id,
                h.frames,
                super::timeline::tai_string(h.at),
                super::timeline::tai_string(h.segment)
            );
        }
        // Held only for the end: a strong ref across the run would keep the
        // element alive after its flow is torn down.
        let Some(appsrc) = self.appsrc.upgrade() else {
            self.halt();
            return;
        };
        match result {
            Ok(frames) => {
                let wall = started.elapsed().as_secs_f64();
                let media = self
                    .stats
                    .output_rate()
                    .map_or(0.0, |(n, d)| frames as f64 * d as f64 / n as f64);
                info!(
                    "Replay {}: export done, {} clips, {} frames ({:.2} s) in {:.2} s, \
                     {:.1}x real time",
                    self.block_id,
                    self.clips.len(),
                    frames,
                    media,
                    wall,
                    if wall > 0.0 { media / wall } else { 0.0 }
                );
                // Held only for the end, as the picture's.
                if let Some(a) = self.audio_appsrc.get().and_then(|w| w.upgrade()) {
                    let _ = a.end_of_stream();
                }
                let _ = appsrc.end_of_stream();
            }
            Err(None) => debug!("Replay {}: offline output stopped", self.block_id),
            Err(Some(e)) => {
                warn!("Replay {}: export failed: {}", self.block_id, e);
                appsrc.post_error_message(gst::error_msg!(
                    gst::StreamError::Failed,
                    ["Replay {}: {}", self.block_id, e]
                ));
            }
        }
        self.halt();
    }

    /// The body of [`Self::offline_loop`]: the number of frames pushed, or
    /// why it stopped (`None`: the flow stopped).
    fn run_offline(&self) -> Result<u64, Option<String>> {
        // Media, frame rate and caps: the first decode.
        let deadline = Instant::now() + OFFLINE_FRAME_TIMEOUT;
        let appsrc = || self.appsrc.upgrade().ok_or(None);
        let grid = loop {
            if !self.alive() {
                return Err(None);
            }
            let appsrc = appsrc()?;
            // A source replay cannot decode: fail now, naming why.
            if let Some(e) = self.current().error() {
                return Err(Some(e));
            }
            // Pushed before the flow is on its way to play, a buffer would
            // be refused (flushing).
            if let (true, true, Some(grid), Some(_)) = (
                appsrc.current_state() >= gst::State::Paused,
                lock(&self.caps).is_some(),
                self.stats.grid(),
                self.timeline.bounds(),
            ) {
                break grid;
            }
            if Instant::now() > deadline {
                return Err(Some(format!(
                    "no media from the source after {:?}",
                    OFFLINE_FRAME_TIMEOUT
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        // Before the first buffer: each source of the clips is looked at, so
        // an export that cannot be finished is refused with nothing written.
        self.preflight_clips()?;
        let (on, od) = self.output_rate.unwrap_or((grid.fps_n, grid.fps_d));
        self.stats.set_output_rate(on, od);
        let mut caps = lock(&self.caps).clone().ok_or(None)?;
        caps.make_mut()
            .set("framerate", gst::Fraction::new(on as i32, od as i32));
        let mut video_info = gst_video::VideoInfo::from_caps(&caps).ok();
        appsrc()?.set_caps(Some(&caps));
        let mut out_caps = caps.clone();
        // The layout of the clip's own picture: the output's, except during
        // a transition between two picture sizes.
        let mut clip_caps = caps.clone();
        // The audio output, if the block has one: one buffer per tick, the
        // sample clock running on across the clips.
        let mut audio_out = self.audio_appsrc.get().and_then(|w| w.upgrade()).map(|a| {
            a.set_caps(Some(&audio_caps()));
            (a.downgrade(), AudioOut::new())
        });
        // The clips' transitions and fades.
        let mut shaper = transitions::Shaper::default();
        let mut picture = video::VideoShaper::default();
        let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
        let period_ns = grid.frame_ns().ceil() as i64;
        let mut last_frame: Option<i64> = None;
        // The output frame counter goes on across the clips: no gap, no
        // restart at 0.
        let mut k: i64 = 0;
        // The source the lane shown plays: the player's until a clip names
        // another. A clip without a source is on the player's.
        let base = self.clip_open.as_ref().map(|(uri, _)| uri.clone());
        let mut shown = base.clone();
        for (n, item) in self.clips.iter().enumerate() {
            let wanted = item.source.clone().or_else(|| base.clone());
            if wanted != shown {
                let (Some(uri), Some((_, open))) = (&wanted, &self.clip_open) else {
                    return Err(Some(format!("clip {}: no way to open its source", n)));
                };
                // Fetched and decoded at the clip's in point before the
                // counter moves: the clip starts with its own picture.
                let aim = in_point_tai(&item.clip).ok_or_else(|| {
                    Some(format!("clip {}: no in point to open its source at", n))
                })?;
                self.open_clip_lane(open.as_ref(), uri, aim)
                    .map_err(|e| e.map(|e| format!("clip {}: source: {}", n, e)))?;
                shown = wanted;
            }
            // Frames are looked up on the grid of the lane shown; the output
            // keeps the player's rate and grid.
            let lookup_ns = self
                .stats
                .grid()
                .map_or(period_ns, |g| g.frame_ns().ceil() as i64);
            let start_rt = tick_rt(k, on, od);
            self.timeline.set_counter(start_rt);
            let applied = self
                .timeline
                .start_clip(&item.clip, start_rt)
                .map_err(|e| Some(format!("clip {}: {}", n, e)))?;
            // The cursor is in the clip: the preflight's aim can go.
            self.current().fetcher.set_aim(None);
            info!(
                "Replay {}: offline clip {} of {} from {} at {}x, output {}/{} fps, caps {}",
                self.block_id,
                n + 1,
                self.clips.len(),
                applied.tai,
                applied.speed,
                on,
                od,
                caps
            );
            if audio_out.is_some() {
                self.plan_clip_audio(&mut shaper, n, &applied, k, (on, od))?;
            }
            self.plan_clip_video(&mut picture, n, &applied, k, (on, od))?;
            let tracks = audio::TrackMask::of(item.audio_tracks.as_deref());
            // As in playback: heard at exactly 1x, silent at any other speed.
            let heard = (applied.speed - 1.0).abs() < 1e-9;
            // The clip's first tick and its last picture: a short segment is
            // held over from this clip only.
            let mut clip_start: Option<i64> = None;
            let mut held: Option<TaiFrame> = None;
            loop {
                let rt = tick_rt(k, on, od);
                self.timeline.set_counter(rt);
                let Some(t_group) = self.timeline.playing_at(rt) else {
                    break;
                };
                self.stats.wanted_tai.store(t_group, Ordering::Relaxed);
                let t = t_group.saturating_sub(self.stats.offset_ns());
                let floor = clip_start.get_or_insert(t).saturating_sub(lookup_ns);
                let OfflinePick {
                    ft,
                    buffer: b,
                    gap,
                    short,
                } = self.wait_frame(t, lookup_ns, floor, held.as_ref())?;
                held = Some((ft, b.clone()));
                self.stats.set_gap(gap);
                if let Some(segment) = short {
                    self.stats.note_held(segment, t_group);
                }
                let repeat = last_frame == Some(ft);
                if self.read_strip && gap.is_none() && short.is_none() && !repeat {
                    if let Some(info) = &video_info {
                        self.check_picture(&b, info, &grid, ft, t);
                    }
                }
                last_frame = Some(ft);
                self.stats
                    .shown_frame
                    .store(grid.nearest_frame(ft), Ordering::Relaxed);
                self.stats.shown_tai.store(ft, Ordering::Relaxed);
                let duration = tick_rt(k + 1, on, od) - rt;
                if let Some((aw, ao)) = audio_out.as_mut() {
                    // Silence is delivered too, so the audio stays in step
                    // with the pictures across a clip that is not heard.
                    if heard {
                        self.wait_audio(ft, t, duration);
                    }
                    let chunk = {
                        let cur = self.current();
                        let d = lock(&cur.decoded);
                        ao.chunk_shaped(
                            &d.audio,
                            rt,
                            duration,
                            Want {
                                source_ns: Some(t),
                                active: heard,
                                tracks,
                            },
                            |first, samples| shaper.apply(first, samples),
                        )
                    };
                    self.stats
                        .audio_levels
                        .update(chunk.as_ref().map(|c| &c.samples[..]), duration);
                    if let (Some(c), Some(a)) = (chunk, aw.upgrade()) {
                        // Blocks while downstream is full, as the picture.
                        a.push_buffer(audio_buffer(&c)).map_err(|e| {
                            debug!("Replay {}: audio push stopped: {:?}", self.block_id, e);
                            None
                        })?;
                    }
                }
                // A clip from a source of another size (`layout_changes`
                // on; off, the preflight refused it): the output goes on in
                // the new layout from this picture, as in playback, or after
                // the transition that fits the two.
                let shown_caps = {
                    let cur = self.current();
                    let d = lock(&cur.decoded);
                    // A repeated picture keeps its layout, also once its
                    // segment is evicted.
                    d.caps_at(ft)
                        .or_else(|| (!repeat).then(|| lock(&cur.caps).clone()).flatten())
                };
                if let Some(c) = shown_caps.filter(|c| *c != clip_caps) {
                    video_info = gst_video::VideoInfo::from_caps(&c).ok();
                    clip_caps = c;
                }
                let wanted = picture.layout(k).unwrap_or(&clip_caps);
                let mut changed: Option<gst::Caps> = None;
                if !same_layout(&out_caps, wanted) {
                    let mut next = wanted.clone();
                    next.make_mut()
                        .set("framerate", gst::Fraction::new(on as i32, od as i32));
                    info!(
                        "Replay {}: output changes layout, {} -> {}",
                        self.block_id, out_caps, next
                    );
                    out_caps = next.clone();
                    changed = Some(next);
                }
                // The transition or fade of this output frame, if any.
                let b = picture.apply(self, k, &b, &clip_caps, &out_caps)?;
                let out = out_buffer(&b, rt, duration, ft, &grid, &tai_caps);
                // Blocks while downstream is full: the backpressure that
                // paces the export. The new caps travel with the first
                // picture in them as a sample: `set_caps` would apply to the
                // pictures of the clip before that are still queued.
                let pushed = match changed {
                    Some(c) => {
                        appsrc()?.push_sample(&gst::Sample::builder().buffer(&out).caps(&c).build())
                    }
                    None => appsrc()?.push_buffer(out),
                };
                pushed.map_err(|e| {
                    debug!("Replay {}: push stopped: {:?}", self.block_id, e);
                    None
                })?;
                self.stats.note_tick(true, Some(t));
                self.timeline.note_pushed(rt, t_group);
                k += 1;
            }
        }
        Ok(k as u64)
    }

    /// Offline, before the first buffer: decode each distinct source of the
    /// clips (the player's included) once at the in point of the first clip
    /// that plays from it (and, for its audio tracks, on to sound in the first
    /// clip that names some), and refuse the whole export when a clip cannot be
    /// finished: its source is of another picture size than the output
    /// (`layout_changes` off), or its `audio_tracks` names a track its source
    /// does not have (only when the block has an audio output, the only case
    /// in which audio is decoded). Nothing is written when it fails.
    fn preflight_clips(&self) -> Result<(), Option<String>> {
        let Some((base, open)) = &self.clip_open else {
            return Ok(());
        };
        let out = lock(&self.caps).clone().ok_or(None)?;
        let want_audio = self.audio_appsrc.get().is_some();
        // The part of the first clip on `uri` that names audio tracks: where
        // that source's tracks are counted. None when no count is needed.
        let tracked_part = |uri: &str| {
            self.clips
                .iter()
                .filter(|c| want_audio && c.source.as_deref().unwrap_or(base) == uri)
                .filter(|c| c.audio_tracks.as_ref().is_some_and(|t| !t.is_empty()))
                .find_map(|c| {
                    let from = in_point_tai(&c.clip)?;
                    Some((from, target_tai(&c.clip.out).unwrap_or(i64::MAX)))
                })
        };
        // The player's own source is already decoded by its lane: its caps
        // are the output's. No second lane for it: one opened for a switch
        // would also refuse a source that is not on real TAI, which an export
        // from it alone accepts. Its lane is aimed at the clip instead.
        let mut seen: HashMap<String, SourceFacts> = HashMap::new();
        seen.insert(
            base.clone(),
            SourceFacts {
                caps: out.clone(),
                audio_tracks: match tracked_part(base) {
                    Some((from, to)) => self.preflight_audio_tracks(&self.current(), from, to)?,
                    None => usize::MAX,
                },
            },
        );
        for (n, item) in self.clips.iter().enumerate() {
            let uri = item.source.as_deref().unwrap_or(base);
            if !seen.contains_key(uri) {
                let aim = in_point_tai(&item.clip).ok_or_else(|| {
                    Some(format!("clip {}: no in point to open its source at", n))
                })?;
                let facts = self
                    .preflight_source(open.as_ref(), uri, aim, tracked_part(uri))
                    .map_err(|e| e.map(|e| format!("clip {}: source: {}", n, e)))?;
                seen.insert(uri.to_string(), facts);
            }
            let facts = &seen[uri];
            if refuses_layout(self.layout_changes, &out, &facts.caps) {
                return Err(Some(format!(
                    "clip {}: its source is {}, the output is {} (the player's source) and \
                     layout_changes is off; turn layout_changes on to let the output change \
                     size at the cut, or use sources of one size",
                    n,
                    layout_name(&facts.caps),
                    layout_name(&out)
                )));
            }
            if want_audio {
                if let Some(k) = item
                    .audio_tracks
                    .iter()
                    .flatten()
                    .find(|k| **k as usize >= facts.audio_tracks)
                {
                    return Err(Some(format!(
                        "clip {}: audio_tracks names track {}, its source has {} audio track(s)",
                        n, k, facts.audio_tracks
                    )));
                }
            }
        }
        Ok(())
    }

    /// Offline: wait until the audio of the segments that hold the picture
    /// `ft` and the time `t` (another one when a picture is held) is decoded
    /// (the picture is stored first), so the audio cut for this tick is not
    /// silence only because it is late. Gives up after
    /// [`OFFLINE_FRAME_TIMEOUT`]: the audio then goes out silent.
    ///
    /// Also waits for a segment that starts before the tick of `period_ns` and
    /// the fade after it end. The audio of the segment before runs a little
    /// past that start (its last AAC frame), and without the next one it looks
    /// like the end of the sound there, so it is faded out: a click. A segment
    /// that failed to decode is not waited for, nor one whose bytes are still
    /// missing after [`OFFLINE_FADE_FETCH_TIMEOUT`].
    fn wait_audio(&self, ft: i64, t: i64, period_ns: i64) {
        let started = Instant::now();
        let deadline = started + OFFLINE_FRAME_TIMEOUT;
        let lane = self.current();
        let at_t: Vec<i64> = lane
            .store()
            .segments_in(t, t.saturating_add(1))
            .iter()
            .map(|s| s.start_ns)
            .collect();
        let reach = t.saturating_add(period_ns + audio::ns_of(audio::FADE as i64));
        let ahead: Vec<i64> = lane
            .store()
            .segments_in(t, reach)
            .iter()
            .map(|s| s.start_ns)
            .filter(|k| *k > t)
            .collect();
        let mut store = lock(&lane.decoded);
        loop {
            let mut pending = store.segments.iter().any(|(k, d)| {
                ((d.first <= ft && ft <= d.last) || at_t.contains(k))
                    && !store.audio_done.contains_key(k)
            });
            if !pending {
                // Locked after `decoded`, as in `schedule`.
                let failed = lock(&lane.failed);
                let fetch_waited = started.elapsed() >= OFFLINE_FADE_FETCH_TIMEOUT;
                pending = ahead.iter().any(|k| {
                    !store.audio_done.contains_key(k)
                        && failed.attempts(k) == 0
                        && (!fetch_waited || lane.store().bytes(*k).is_some())
                });
            }
            if !pending || !self.alive() {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                warn!(
                    "Replay {}: the audio at TAI {} was not decoded within {:?}; it goes out silent",
                    self.block_id,
                    super::timeline::tai_string(ft),
                    OFFLINE_FRAME_TIMEOUT
                );
                return;
            }
            store = lane
                .frame_ready
                .wait_timeout(store, (deadline - now).min(Duration::from_millis(50)))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// The frame that holds `t`, waiting until it is decoded: the latest
    /// frame at or before `t`, in a hole of the recording the last frame
    /// before the hole (and the hole), or in a decoded segment that is short
    /// of frames the one [`held_in_short`] gives. An error at once when that
    /// finds no picture to show, else after [`OFFLINE_FRAME_TIMEOUT`]; `None`
    /// when the player stops.
    fn wait_frame(
        &self,
        t: i64,
        period_ns: i64,
        floor: i64,
        last: Option<&TaiFrame>,
    ) -> Result<OfflinePick, Option<String>> {
        let deadline = Instant::now() + OFFLINE_FRAME_TIMEOUT;
        // The lane shown: a clip of another source puts its lane there before
        // its first tick (`open_clip_lane`).
        let lane = self.current();
        let mut store = lock(&lane.decoded);
        loop {
            if let Some((ft, b)) = frame_holding(&store.frames, t, period_ns) {
                return Ok(OfflinePick {
                    ft,
                    buffer: b,
                    gap: None,
                    short: None,
                });
            }
            if let Some(h) = lane.store().hold().filter(|h| h.holds(t)) {
                if let Some((ft, b)) = held_in(&store, &h.seg) {
                    return Ok(OfflinePick {
                        ft,
                        buffer: b,
                        gap: Some(h.hole),
                        short: None,
                    });
                }
            }
            let listed = lane
                .store()
                .segments_in(t, t.saturating_add(self.decode_ahead_ns));
            match held_in_short(&store, &listed, t, floor, last) {
                Some(ShortPick::Show(segment, (ft, b))) => {
                    return Ok(OfflinePick {
                        ft,
                        buffer: b,
                        gap: None,
                        short: Some(segment),
                    });
                }
                Some(ShortPick::NoPicture(segment)) => {
                    return Err(Some(no_picture_to_show(segment, t)));
                }
                None => {}
            }
            if !self.alive() {
                return Err(None);
            }
            let now = Instant::now();
            if now >= deadline {
                let mut inflight: Vec<i64> = lock(&lane.inflight).keys().copied().collect();
                inflight.sort_unstable();
                return Err(Some(format!(
                    "the frame at TAI {} was not decoded within {:?} (the lane holds {}; \
                     decoding: {} segment(s); decodes: [{}])",
                    super::timeline::tai_string(t),
                    OFFLINE_FRAME_TIMEOUT,
                    store.describe(),
                    inflight.len(),
                    lane.stats().describe_decodes()
                )));
            }
            store = lane
                .frame_ready
                .wait_timeout(store, (deadline - now).min(Duration::from_millis(50)))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// Diagnostics on a new pushed picture of the test material: the bitstrip
    /// (frame number from the group origin, same-rate material) and the
    /// burned-in capture time, which must hold the group time `t` of the tick.
    /// `shown_tai` is the frame's own TAI.
    fn check_picture(
        &self,
        b: &gst::Buffer,
        info: &gst_video::VideoInfo,
        grid: &super::grid::FrameGrid,
        shown_tai: i64,
        t: i64,
    ) {
        let n = diagnostic_read_spike_bitstrip(b, info).map_or(-1, i64::from);
        self.stats.strip_frame.store(n, Ordering::Relaxed);
        if let Some(origin) = self.timeline.origin_on(grid) {
            if n != grid.nearest_frame(shown_tai) - origin {
                self.stats.strip_mismatches.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Some(us) = read_code_utc_us(b, info) {
            self.stats.code_utc_us.store(us as i64, Ordering::Relaxed);
            self.stats.time_checked.fetch_add(1, Ordering::Relaxed);
            let captured = us as i64 * 1000 + strom_types::tai::TAI_MINUS_UTC_NS as i64;
            if !holds(captured, grid.frame_ns() as i64, t) {
                self.stats.time_errors.fetch_add(1, Ordering::Relaxed);
                debug!(
                    "Replay {}: picture captured at {} does not hold group time {} ({} ns)",
                    self.block_id,
                    captured,
                    t,
                    t - captured
                );
            }
        }
    }
}

/// The caps of the audio outputs.
pub(super) fn audio_caps() -> gst::Caps {
    gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("rate", audio::RATE as i32)
        .field("channels", audio::CHANNELS as i32)
        .field("channel-mask", gst::Bitmask::new(0x3))
        .build()
}

/// The buffer for one tick's audio, on running time.
pub(super) fn audio_buffer(c: &audio::Chunk) -> gst::Buffer {
    let bytes: Vec<u8> = c.samples.iter().flat_map(|v| v.to_le_bytes()).collect();
    let mut buf = gst::Buffer::from_mut_slice(bytes);
    if let Some(m) = buf.get_mut() {
        m.set_pts(gst::ClockTime::from_nseconds(c.pts_ns.max(0) as u64));
        m.set_duration(gst::ClockTime::from_nseconds(c.duration_ns as u64));
    }
    buf
}

/// The output buffer for a tick at running time `rt`: the decoded frame,
/// restamped, carrying the capture time (TAI) of the source frame shown.
fn out_buffer(
    b: &gst::Buffer,
    rt: i64,
    duration: i64,
    shown_tai: i64,
    grid: &super::grid::FrameGrid,
    tai_caps: &gst::Caps,
) -> gst::Buffer {
    let mut out = b.copy();
    if let Some(o) = out.get_mut() {
        o.set_pts(gst::ClockTime::from_nseconds(rt as u64));
        o.set_dts(gst::ClockTime::NONE);
        o.set_duration(gst::ClockTime::from_nseconds(duration as u64));
        if shown_tai >= 0 {
            gst::ReferenceTimestampMeta::add(
                o,
                tai_caps,
                gst::ClockTime::from_nseconds(shown_tai as u64),
                gst::ClockTime::from_nseconds(grid.frame_ns() as u64),
            );
        }
    }
    out
}

/// The segments to send to the decode workers, most urgent first: not done
/// (decoded, or no bytes yet), not in flight, and not waiting out a failure.
/// Marks them in flight; at most `workers` are in flight at once.
fn pick_decodes(
    wanted: &[Arc<Segment>],
    done: impl Fn(i64) -> bool,
    inflight: &mut HashMap<i64, Decode>,
    failed: &Backoff<i64>,
    workers: usize,
    now: Instant,
) -> Vec<Arc<Segment>> {
    let mut out = Vec::new();
    for s in wanted {
        if inflight.len() >= workers {
            break;
        }
        let key = s.start_ns;
        if inflight.contains_key(&key) || !failed.ready(&key, now) || done(key) {
            continue;
        }
        inflight.insert(key, Decode::asked(s.end_ns, now));
        out.push(Arc::clone(s));
    }
    out
}

/// What the preroll of a segment's audio comes from.
#[derive(Clone)]
enum Preroll {
    /// The last coded frames of the segment before it (see `preroll_tail`).
    Tail(Vec<Vec<CodedFrame>>),
    /// That segment's bytes, still to be demuxed.
    Object(Arc<Vec<u8>>),
}

/// The preroll of `seg` from the segment before it in `lane`, when that one
/// ends where `seg` starts and is at hand: the frames kept from its decode,
/// else its bytes.
fn preroll_of(lane: &Lane, seg: &Segment) -> Option<Preroll> {
    const SLACK: i64 = 100_000_000;
    let store = lane.store();
    let previous = store
        .segments_in(seg.start_ns - SLACK, seg.start_ns)
        .into_iter()
        .filter(|s| s.start_ns < seg.start_ns && (s.end_ns - seg.start_ns).abs() <= SLACK)
        .max_by_key(|s| s.start_ns)?;
    let tail = lock(&lane.decoded).tails.get(&previous.start_ns).cloned();
    match tail {
        Some(t) => Some(Preroll::Tail(t)),
        None => store.bytes(previous.start_ns).map(Preroll::Object),
    }
}

/// The TAI (group time) a clip starts at, from its in point as an export
/// takes it: `t` or `utc`.
fn in_point_tai(clip: &Clip) -> Option<i64> {
    target_tai(&clip.in_point)
}

/// The TAI (group time) of a clip's in or out point.
fn target_tai(at: &strom_types::replay::ReplayTarget) -> Option<i64> {
    match (&at.t, &at.utc) {
        (Some(t), _) => t.trim().parse().ok(),
        (None, Some(u)) => strom_types::tai::parse_utc(u).map(strom_types::tai::utc_to_tai_ns),
        _ => None,
    }
}

/// A segment for a decode worker, and the lane it is from.
type DecodeJob = (Arc<Lane>, Arc<Segment>);

/// Whether a segment decoded as `decoded` is refused because the output so far
/// is `out`: only without `layout_changes`, and only for another layout.
fn refuses_layout(layout_changes: bool, out: &gst::Caps, decoded: &gst::Caps) -> bool {
    !layout_changes && !same_layout(out, decoded)
}

/// A layout for a message: size and format, else the caps as they are.
fn layout_name(caps: &gst::Caps) -> String {
    match gst_video::VideoInfo::from_caps(caps) {
        Ok(i) => format!("{}x{} {}", i.width(), i.height(), i.format()),
        Err(_) => caps.to_string(),
    }
}

/// Whether frames in caps `b` can go out under caps `a`: same memory,
/// format, size and interlacing (frame rate and colorimetry aside).
fn same_layout(a: &gst::Caps, b: &gst::Caps) -> bool {
    let memory = |c: &gst::Caps| {
        c.features(0)
            .map_or_else(|| "memory:SystemMemory".to_string(), |f| f.to_string())
    };
    if memory(a) != memory(b) {
        return false;
    }
    match (
        gst_video::VideoInfo::from_caps(a),
        gst_video::VideoInfo::from_caps(b),
    ) {
        (Ok(a), Ok(b)) => {
            a.format() == b.format()
                && a.width() == b.width()
                && a.height() == b.height()
                && a.interlace_mode() == b.interlace_mode()
        }
        _ => a == b,
    }
}

/// The caps of an output of `rate` in the layout of `wanted`: `out`, the
/// output's caps so far, when it has that layout already.
fn in_layout(out: &gst::Caps, wanted: &gst::Caps, (num, den): (u32, u32)) -> gst::Caps {
    if same_layout(out, wanted) {
        return out.clone();
    }
    let mut next = wanted.clone();
    next.make_mut()
        .set("framerate", gst::Fraction::new(num as i32, den as i32));
    next
}

/// Whether a frame captured at `captured` (TAI) with period `period` is the
/// one on screen at group time `t`: it started at or before `t` and the next
/// had not started. 1 ms of slack for timestamp rounding in the store.
fn holds(captured: i64, period: i64, t: i64) -> bool {
    const SLACK: i64 = 1_000_000;
    captured <= t + SLACK && t < captured + period + SLACK
}

impl Drop for ReplayPlayer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Owner of a player for its flow's lifetime: shuts the player down when
/// dropped. The player's own threads hold it too, so its `Drop` alone would
/// not run while they live.
pub struct PlayerGuard(pub Arc<ReplayPlayer>);

impl Drop for PlayerGuard {
    fn drop(&mut self) {
        self.0.shutdown();
    }
}

/// Diagnostics only, for the spike's test material (not a general picture
/// reader): its bitstrip is 20 blocks of 48x32 px at the top left of a
/// 1920-wide picture, white = 1, LSB first. Read only with
/// `STROM_REPLAY_BITSTRIP=1`; other pictures give a meaningless number.
fn diagnostic_read_spike_bitstrip(buf: &gst::Buffer, info: &gst_video::VideoInfo) -> Option<u32> {
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf.as_ref(), info).ok()?;
    let y = frame.plane_data(0).ok()?;
    let stride = info.stride()[0] as usize;
    let sx = info.width() as f64 / 1920.0;
    let row = (16.0 * sx) as usize;
    let mut n = 0u32;
    for i in 0..20 {
        let x = ((i as f64 + 0.5) * 48.0 * sx) as usize;
        if *y.get(row * stride + x)? > 128 {
            n |= 1 << i;
        }
    }
    Some(n)
}

/// Read the burned-in UTC code row of the Reference Timestamp block
/// (`burn_in`), in microseconds. `None` when the picture has none.
/// Diagnostics only.
fn read_code_utc_us(buf: &gst::Buffer, info: &gst_video::VideoInfo) -> Option<u64> {
    use crate::blocks::builtin::reference_timestamp::burn_in::{decode_cells, Layout, CODE_CELLS};
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf.as_ref(), info).ok()?;
    let y = frame.plane_data(0).ok()?;
    let stride = info.stride()[0] as usize;
    let l = Layout::for_frame(info.width(), info.height())?;
    let row = (l.code_y + l.cell_h / 2) as usize;
    let cells: Vec<bool> = (0..CODE_CELLS)
        .map(|c| {
            let x = (c * l.cell_w + l.cell_w / 2) as usize;
            y.get(row * stride + x).is_some_and(|v| *v > 128)
        })
        .collect();
    decode_cells(&cells)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::builtin::mediaplayer::replay::source::Location;

    fn seg(i: i64) -> Arc<Segment> {
        Arc::new(Segment {
            start_ns: i * S,
            end_ns: (i + 1) * S,
            ts_offset_ns: 0,
            object_start_ns: None,
            object_id: i.to_string(),
            location: Location::Urls(vec![]),
        })
    }

    /// A decoded segment short of the tick's frame: the clip's latest picture
    /// is held, or the first one there is when the clip starts on the missing
    /// frames, and with neither there is no picture. A segment not decoded
    /// gives nothing yet.
    #[test]
    fn a_short_segment_holds_only_a_picture_of_the_clip() {
        gst::init().unwrap();
        const MS: i64 = 1_000_000;
        let listed = vec![seg(1), seg(2)];
        let mut store = FrameStore::default();
        // Segment 1 lacks its first 200 ms; the picture before it is at 960 ms.
        for ft in [960 * MS, 1200 * MS] {
            store.frames.insert(ft, gst::Buffer::new());
        }
        let pick = |store: &FrameStore, t: i64, floor: i64, last: Option<&TaiFrame>| {
            held_in_short(store, &listed, t, floor, last).map(|p| match p {
                ShortPick::Show(s, (ft, _)) => (s, Some(ft)),
                ShortPick::NoPicture(s) => (s, None),
            })
        };
        let t = 1080 * MS;
        assert_eq!(pick(&store, t, 0, None), None, "not decoded");
        store.segments.insert(
            S,
            DecodedSegment {
                first: 1200 * MS,
                last: 1200 * MS,
                bytes: 0,
            },
        );
        // The clip began before the hole: hold its picture, stored or pushed.
        assert_eq!(pick(&store, t, 0, None), Some((S, Some(960 * MS))));
        let last = (920 * MS, gst::Buffer::new());
        assert_eq!(
            pick(&store, t, 1040 * MS, Some(&last)),
            Some((S, Some(920 * MS)))
        );
        // The clip begins on the missing frames: the first one there is.
        assert_eq!(pick(&store, t, 1040 * MS, None), Some((S, Some(1200 * MS))));
        // Past the last frame of the segment, with nothing of the clip to
        // hold: the next segment's first, once that is decoded.
        let t = 1600 * MS;
        assert_eq!(pick(&store, t, 1560 * MS, None), None);
        // No segment listed after it: there is no picture to show.
        assert!(matches!(
            held_in_short(&store, &listed[..1], t, 1560 * MS, None),
            Some(ShortPick::NoPicture(S))
        ));
        store.frames.insert(2 * S, gst::Buffer::new());
        assert_eq!(pick(&store, t, 1560 * MS, None), None);
        store.segments.insert(
            2 * S,
            DecodedSegment {
                first: 2 * S,
                last: 2 * S,
                bytes: 0,
            },
        );
        assert_eq!(pick(&store, t, 1560 * MS, None), Some((S, Some(2 * S))));
    }

    #[test]
    fn a_failed_decode_waits_before_it_is_sent_again() {
        let wanted: Vec<_> = (0..3).map(seg).collect();
        let mut failed = Backoff::new(Duration::from_millis(250), Duration::from_secs(10));
        let t0 = Instant::now();
        let mut inflight = HashMap::new();
        let keys = |v: Vec<Arc<Segment>>| v.iter().map(|s| s.start_ns / S).collect::<Vec<_>>();

        let first = pick_decodes(&wanted, |_| false, &mut inflight, &failed, 2, t0);
        assert_eq!(keys(first), vec![0, 1]);
        // Segment 0 fails and leaves flight; 1 is still in flight.
        inflight.remove(&0);
        failed.fail(0, t0);
        let next = pick_decodes(&wanted, |_| false, &mut inflight, &failed, 2, t0);
        assert_eq!(
            keys(next),
            vec![2],
            "the failed segment is not retried at once"
        );
        inflight.clear();
        let later = t0 + Duration::from_millis(250);
        let retry = pick_decodes(&wanted, |_| false, &mut inflight, &failed, 2, later);
        assert_eq!(keys(retry), vec![0, 1]);
    }

    #[test]
    fn a_source_that_changes_size_is_followed_per_segment() {
        gst::init().unwrap();
        let caps = |h: i32| {
            gst::Caps::builder("video/x-raw")
                .field("format", "NV12")
                .field("width", 1280)
                .field("height", h)
                .field("framerate", gst::Fraction::new(25, 1))
                .build()
        };
        let mut store = FrameStore::default();
        for (start, first, last, h) in [(0, 0, 9, 720), (10, 10, 19, 534)] {
            store.segments.insert(
                start,
                DecodedSegment {
                    first,
                    last,
                    bytes: 1,
                },
            );
            store.layouts.insert(start, caps(h));
        }
        assert_eq!(store.caps_at(5), Some(caps(720)));
        assert_eq!(store.caps_at(15), Some(caps(534)));
        assert_eq!(store.caps_at(25), None);
        store.evict_except(&HashSet::from([10]));
        assert_eq!(store.caps_at(5), None);
        assert_eq!(store.caps_at(15), Some(caps(534)));
    }

    #[test]
    fn segments_in_another_layout_are_told_apart() {
        gst::init().unwrap();
        let caps = |w: i32, rate: i32| {
            gst::Caps::builder("video/x-raw")
                .field("format", "NV12")
                .field("width", w)
                .field("height", 720)
                .field("framerate", gst::Fraction::new(rate, 1))
                .build()
        };
        assert!(same_layout(&caps(1280, 50), &caps(1280, 25)));
        assert!(!same_layout(&caps(1280, 50), &caps(1920, 50)));
        // Frames in CUDA memory cannot go out under system-memory caps.
        let mut cuda = caps(1280, 50);
        cuda.make_mut()
            .set_features(0, Some(gst::CapsFeatures::new(["memory:CUDAMemory"])));
        assert!(!same_layout(&caps(1280, 50), &cuda));
        assert!(same_layout(&cuda, &cuda.clone()));
    }

    /// The gate: without `layout_changes` a segment in another layout is
    /// refused, as on main; with it, it is not. The same layout is never.
    #[test]
    fn a_segment_in_another_layout_is_refused_only_without_layout_changes() {
        gst::init().unwrap();
        let caps = |w: i32| {
            gst::Caps::builder("video/x-raw")
                .field("format", "NV12")
                .field("width", w)
                .field("height", 720)
                .field("framerate", gst::Fraction::new(50, 1))
                .build()
        };
        assert!(refuses_layout(false, &caps(1280), &caps(1920)));
        assert!(!refuses_layout(true, &caps(1280), &caps(1920)));
        assert!(!refuses_layout(false, &caps(1280), &caps(1280)));
        assert!(!refuses_layout(true, &caps(1280), &caps(1280)));
    }

    #[test]
    fn a_loop_head_is_pinned_once() {
        let mut wanted: Vec<_> = (5..8).map(seg).collect();
        pin_loop_head(&mut wanted, vec![seg(0), seg(1), seg(5)]);
        let keys: Vec<_> = wanted.iter().map(|s| s.start_ns / S).collect();
        assert_eq!(keys, vec![5, 6, 7, 0, 1]);
    }

    #[test]
    fn decoded_window_keeps_to_its_budget() {
        let wanted: Vec<_> = (0..6).map(seg).collect();
        let mb = 1u64 << 20;
        // 155 MB a segment (1 s of 1080p50 NV12), 512 MB budget: three fit.
        let kept = within_budget(&wanted, |_| 155 * mb, 512 * mb, 2);
        assert_eq!(kept.len(), 3);
        // The segment under the cursor and the next are always kept.
        let kept = within_budget(&wanted, |_| 1000 * mb, 512 * mb, 2);
        assert_eq!(kept.len(), 2);
        // Also with a budget of nothing (`decoded_budget` with `mb: 0`).
        let kept = within_budget(&wanted, |_| 155 * mb, 0, 2);
        assert_eq!(kept.len(), 2);
        // Sizes not known yet (nothing decoded) do not hold anything back.
        let kept = within_budget(&wanted, |_| 0, 512 * mb, 2);
        assert_eq!(kept.len(), 6);
    }

    #[test]
    fn frame_store_estimates_undecoded_segments() {
        let mut store = FrameStore {
            bytes_per_s: 100.0,
            ..Default::default()
        };
        store.segments.insert(
            0,
            DecodedSegment {
                first: 0,
                last: 49,
                bytes: 70,
            },
        );
        assert_eq!(store.size_of(&seg(0)), 70);
        assert_eq!(store.size_of(&seg(1)), 100);
    }

    #[test]
    fn evicting_a_segment_keeps_the_frames_of_one_that_overlaps_it() {
        gst::init().unwrap();
        let mut store = FrameStore::default();
        // Segment 0 holds frames 0..=9, segment 5 (overlapping) 5..=14.
        for f in 0..15 {
            store.frames.insert(f, gst::Buffer::new());
        }
        let span = |first, last| DecodedSegment {
            first,
            last,
            bytes: 0,
        };
        store.segments.insert(0, span(0, 9));
        store.segments.insert(5, span(5, 14));
        let doomed = store.evict_except(&HashSet::from([5]));
        assert_eq!(doomed.len(), 5);
        assert_eq!(
            store.frames.keys().copied().collect::<Vec<_>>(),
            (5..15).collect::<Vec<_>>()
        );
        assert!(store.segments.contains_key(&5) && !store.segments.contains_key(&0));
    }

    #[test]
    fn done_segments_are_not_sent() {
        let wanted: Vec<_> = (0..3).map(seg).collect();
        let failed = Backoff::new(Duration::from_millis(250), Duration::from_secs(10));
        let mut inflight = HashMap::new();
        let got = pick_decodes(
            &wanted,
            |k| k != S,
            &mut inflight,
            &failed,
            2,
            Instant::now(),
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].start_ns, S);
    }

    #[test]
    fn a_frame_is_found_by_its_own_start_after_a_phase_change() {
        // The first run's frames start on the 20 ms grid; after a restart
        // (and a gap) the source's frames start 8.8 ms later in the period.
        let p = 20_000_000;
        let shift = 8_800_000;
        let mut frames = BTreeMap::new();
        for i in 0..10 {
            frames.insert(i * p, i);
        }
        let run2 = 100 * p + shift;
        for i in 0..10 {
            frames.insert(run2 + i * p, 100 + i);
        }
        // Inside the second run, the frame shown is the one captured last
        // at or before the group time.
        assert_eq!(
            frame_holding(&frames, run2 + p + 5_000_000, p),
            Some((run2 + p, 101))
        );
        // Just before a frame of the second run starts: the one before it,
        // not the frame the first run's grid would name.
        assert_eq!(
            frame_holding(&frames, run2 + 2 * p - 1, p),
            Some((run2 + p, 101))
        );
        assert_eq!(frame_holding(&frames, run2 - 1, p), None);
        assert_eq!(frame_holding(&frames, 5 * p + 1, p), Some((5 * p, 5)));
        // A frame not decoded is a miss, not the frame before it.
        frames.remove(&(3 * p));
        assert_eq!(frame_holding(&frames, 3 * p + 1, p), None);
    }

    #[test]
    fn a_hole_shows_the_last_frame_before_it() {
        gst::init().unwrap();
        let p = 20_000_000;
        let mut store = FrameStore::default();
        // Segment 0..1 s decoded; the cursor was at 50 s and showed a frame
        // there; segment 1 s.. is a hole.
        for i in 0..50 {
            store.frames.insert(i * p, gst::Buffer::new());
        }
        store.segments.insert(
            0,
            DecodedSegment {
                first: 0,
                last: 49 * p,
                bytes: 0,
            },
        );
        store.frames.insert(50 * S, gst::Buffer::new());
        let h = Hold {
            seg: seg(0),
            hole: (S, 93 * S),
        };
        // A seek to 20 s: no frame holds it, and the frame before 20 s in the
        // store would be far off; the hold is the last frame of segment 0.
        assert!(frame_holding(&store.frames, 20 * S, p).is_none());
        assert!(h.holds(20 * S));
        assert_eq!(held_in(&store, &h.seg).map(|(t, _)| t), Some(49 * p));
        assert!(!h.holds(93 * S));
        // Not decoded yet: nothing to hold.
        store.segments.clear();
        assert!(held_in(&store, &h.seg).is_none());
    }

    /// An index that is never read.
    struct NoIndex;

    #[async_trait::async_trait]
    impl SourceIndex for NoIndex {
        fn describe(&self) -> String {
            "none".into()
        }
        fn may_grow(&self) -> bool {
            false
        }
        async fn info(&self) -> anyhow::Result<super::super::source::SourceInfo> {
            anyhow::bail!("not read")
        }
        async fn list(&self, _: i64, _: i64) -> anyhow::Result<Vec<Segment>> {
            anyhow::bail!("not read")
        }
        async fn first(&self) -> anyhow::Result<Option<Segment>> {
            anyhow::bail!("not read")
        }
        async fn last(&self) -> anyhow::Result<Option<Segment>> {
            anyhow::bail!("not read")
        }
        async fn fetch(&self, _: &Segment) -> anyhow::Result<Vec<u8>> {
            anyhow::bail!("not read")
        }
    }

    fn opened(uri: &str) -> Result<OpenedSource, String> {
        Ok(OpenedSource {
            index: Arc::new(NoIndex),
            uri: uri.to_string(),
            ident: SourceIdent {
                source: Some(uri.to_string()),
                ..Default::default()
            },
            media: Default::default(),
        })
    }

    /// A player that is not started: the test drives it.
    fn idle_player(block_id: &str) -> Arc<ReplayPlayer> {
        gst::init().unwrap();
        let appsrc = gst::ElementFactory::make("appsrc")
            .build()
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        ReplayPlayer::new(
            block_id,
            Arc::new(NoIndex),
            super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g"),
            &appsrc,
            2,
            4,
            Output::default(),
            super::super::decode::PipelineThreads::Outside,
        )
    }

    /// The output tick frees nothing when it replaces the picture shown:
    /// not one that only it holds, nor one held elsewhere too (#1865).
    #[test]
    fn the_tick_does_not_free_the_picture_it_replaces() {
        gst::init().unwrap();
        const ID: &str = "tick_hand_over";
        let freed = slow_release::slow_decoded(ID, Duration::from_millis(20));
        let player = idle_player(ID);
        let mut pictures = [gst::Buffer::new(), gst::Buffer::new()];
        slow_release::apply_decoded(ID, pictures.iter_mut());
        let [alone, held] = pictures;
        let mut last = Some((0, alone));
        let handed_over = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name(format!("replay-tick-{ID}"))
                .spawn_scoped(scope, || {
                    [
                        player.keep_shown(&mut last, (1, held.clone())),
                        player.keep_shown(&mut last, (2, gst::Buffer::new())),
                    ]
                })
                .unwrap()
                .join()
                .unwrap()
        });
        player.end_release();
        assert_eq!(freed.counts(), (1, 0), "(all, on the tick)");
        assert_eq!(handed_over, [true, false]);
        assert_eq!(player.transition_bytes.load(Ordering::Relaxed), 0);
        drop(held);
        assert_eq!(freed.counts(), (2, 0), "(all, on the tick)");
    }

    /// The line of a standstill with misses says what the lane was doing for
    /// the last time missed (#1865).
    #[test]
    fn a_standstill_with_misses_says_what_the_lane_was_doing() {
        let player = idle_player("stood");
        let lane = player.current();
        let ago = |ms: u64| {
            Instant::now()
                .checked_sub(Duration::from_millis(ms))
                .unwrap()
        };
        let say = |misses: u64, missed: i64| {
            let (logs, _guard) = crate::redact::test_logs::capture();
            let stood = stall::Stood {
                ns: 400_000_000,
                misses,
            };
            player.say_stood(&stood, 1.0, Some(missed));
            logs.text()
        };
        let line = say(3, S / 2);
        assert!(
            line.contains("without a decoded frame; its segment: not asked for"),
            "{line}"
        );
        lock(&lane.inflight).insert(0, Decode::asked(S, ago(5000)));
        let line = say(3, S / 2);
        assert!(
            line.contains("its segment: queued for a worker, asked 50"),
            "{line}"
        );
        lane.decode_started(0, ago(3000));
        let line = say(3, S / 2);
        assert!(line.contains("its segment: decoding for 30"), "{line}");
        assert!(line.contains(" ms, asked 50"), "{line}");
        lane.decode_ended(0, ago(1000));
        assert!(lock(&lane.inflight).is_empty());
        let line = say(3, S / 2);
        assert!(line.contains("its segment: decode ended 10"), "{line}");
        assert!(line.contains(" ms ago, begun 30"), "{line}");
        // Another segment's time, and a standstill with no misses.
        let line = say(3, S);
        assert!(line.contains("its segment: not asked for"), "{line}");
        let line = say(0, S / 2);
        assert!(!line.contains("its segment"), "{line}");
    }

    /// A switch that replaces the lane prepared for a queued clip: once the
    /// switch is over, the clip is prepared again (on the source the angle
    /// shows then), so it has a lane when the queue starts it.
    #[test]
    fn a_switch_over_a_prepared_clip_prepares_it_again() {
        use super::super::timeline::{get_or_create, parse_command, TimeDomain};
        const BASE: i64 = 1_800_000_000_000_000_000;
        gst::init().unwrap();
        let appsrc = gst::ElementFactory::make("appsrc")
            .build()
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let open: Arc<OpenSource> = Arc::new(opened);
        let player = ReplayPlayer::new(
            "a",
            Arc::new(NoIndex),
            Arc::clone(&tl),
            &appsrc,
            2,
            4,
            Output {
                switching: Some(("cam1".into(), open)),
                ..Default::default()
            },
            super::super::decode::PipelineThreads::Outside,
        );
        player.stats.start_tai.store(BASE, Ordering::Relaxed);
        player.stats.end_tai.store(BASE + 60 * S, Ordering::Relaxed);
        player.stats.init_grid(50, 1, BASE);
        player.stats.set_time_domain(TimeDomain::Tai);
        // Running, without its threads: the test drives it.
        player.started.store(true, Ordering::SeqCst);
        tl.apply(
            parse_command(serde_json::json!({"cmd": "cue_next",
                "in": {"t": (BASE + 10 * S).to_string()},
                "out": {"t": (BASE + 11 * S).to_string()},
                "source": "cam2", "block": "a"}))
            .unwrap(),
        )
        .unwrap();
        let pending_item = || player.lanes().1.map(|p| (p.item, p.uri.clone()));
        player.prepare_queued();
        assert_eq!(pending_item(), Some((1, Some("cam2".into()))));
        // A switch of the angle meanwhile replaces the clip's lane.
        player.begin_switch(opened("cam3").unwrap(), None);
        assert_eq!(pending_item(), Some((0, Some("cam3".into()))));
        // The switch is over (as if shown): the clip is prepared again.
        lock(&player.lanes).pending.take().unwrap().halt();
        player.prepare_queued();
        assert_eq!(pending_item(), Some((1, Some("cam2".into()))));
        player.shutdown();
    }

    /// A switch the player gives up takes the other source's media out of
    /// the group's range again, and the cue that lay in it (#1692).
    #[tokio::test]
    async fn a_given_up_switch_returns_the_range_to_the_source_shown() {
        use super::super::timeline::switch_tests::Media;
        use super::super::timeline::{get_or_create, parse_command, TimeDomain};
        const BASE: i64 = 1_800_000_000_000_000_000;
        const FAR: i64 = BASE + 3600 * S;
        gst::init().unwrap();
        let appsrc = gst::ElementFactory::make("appsrc")
            .build()
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let open: Arc<OpenSource> = Arc::new(|uri: &str| {
            opened(uri).map(|o| OpenedSource {
                index: Arc::new(Media(Some((FAR, FAR + 10 * S)))),
                ..o
            })
        });
        let player = ReplayPlayer::new(
            "a",
            Arc::new(NoIndex),
            Arc::clone(&tl),
            &appsrc,
            2,
            4,
            Output {
                switching: Some(("cam1".into(), open)),
                ..Default::default()
            },
            super::super::decode::PipelineThreads::Outside,
        );
        player.stats.start_tai.store(BASE, Ordering::Relaxed);
        player.stats.end_tai.store(BASE + 60 * S, Ordering::Relaxed);
        player.stats.init_grid(50, 1, BASE);
        player.stats.set_time_domain(TimeDomain::Tai);
        // As built: registered, with the player as its own switch control.
        player.started.store(true, Ordering::SeqCst);
        tl.apply_reading(
            parse_command(serde_json::json!({"cmd": "cue",
                "in": {"t": (FAR + 2 * S).to_string()},
                "out": {"t": (FAR + 4 * S).to_string()},
                "source": "clip"}))
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(tl.bounds().unwrap().end, FAR + 10 * S);
        let lane = player.lanes().1.expect("a switch is pending");
        *lock(&lane.error) = Some("cannot be decoded".into());
        assert_eq!(
            player.settle_switch(Some(FAR + 2 * S), 0),
            lane::Settle::None
        );
        assert_eq!(tl.bounds().unwrap().end, BASE + 60 * S);
        assert!(tl.cue().is_none());
        player.shutdown();
    }

    /// A queued clip on a source that does not overlap the one shown, whose
    /// lane failed before the clip started or was never prepared, still plays
    /// its time; once it is over the group's range is the shown media again,
    /// for the cursor and for a `cue` without `source` (#1692).
    #[tokio::test]
    async fn a_clip_without_a_lane_leaves_no_range_behind() {
        use super::super::timeline::switch_tests::Media;
        use super::super::timeline::{get_or_create, parse_command, CommandError, TimeDomain};
        const BASE: i64 = 1_800_000_000_000_000_000;
        const FAR: i64 = BASE + 3600 * S;
        gst::init().unwrap();
        for prepared in [true, false] {
            let appsrc = gst::ElementFactory::make("appsrc")
                .build()
                .unwrap()
                .downcast::<gst_app::AppSrc>()
                .unwrap();
            let tl = get_or_create(uuid::Uuid::new_v4(), "g");
            let open: Arc<OpenSource> = Arc::new(|uri: &str| {
                opened(uri).map(|o| OpenedSource {
                    index: Arc::new(Media(Some((FAR, FAR + 10 * S)))),
                    ..o
                })
            });
            let player = ReplayPlayer::new(
                "a",
                Arc::new(NoIndex),
                Arc::clone(&tl),
                &appsrc,
                2,
                4,
                Output {
                    switching: Some(("cam1".into(), open)),
                    ..Default::default()
                },
                super::super::decode::PipelineThreads::Outside,
            );
            player.stats.start_tai.store(BASE, Ordering::Relaxed);
            player.stats.end_tai.store(BASE + 60 * S, Ordering::Relaxed);
            player.stats.init_grid(50, 1, BASE);
            player.stats.set_time_domain(TimeDomain::Tai);
            player.started.store(true, Ordering::SeqCst);
            let at =
                |cmd: serde_json::Value, rt: i64| tl.apply_req_at(parse_command(cmd).unwrap(), rt);
            let cue = |from: i64| {
                serde_json::json!({"cmd": "cue", "in": {"t": from.to_string()},
                    "out": {"t": (from + S).to_string()}})
            };
            at(cue(BASE + 10 * S), S).unwrap();
            tl.apply_reading(
                parse_command(serde_json::json!({"cmd": "cue_next",
                    "in": {"t": (FAR + 2 * S).to_string()},
                    "out": {"t": (FAR + 4 * S).to_string()},
                    "source": "clip"}))
                .unwrap(),
            )
            .await
            .unwrap();
            if prepared {
                player.prepare_queued();
                let lane = player.lanes().1.expect("the clip's lane");
                *lock(&lane.error) = Some("cannot be decoded".into());
                assert_eq!(
                    player.settle_switch(Some(BASE + 10 * S), 0),
                    lane::Settle::None
                );
                assert!(player.lanes().1.is_none());
            }
            at(serde_json::json!({"cmd": "play"}), 10 * S).unwrap();
            // The clip plays its time.
            assert_eq!(tl.cursor_item(12 * S), Some((FAR + 3 * S, 1)));
            assert_eq!(tl.bounds().unwrap().end, FAR + 10 * S);
            player.prepare_queued();
            assert!(player.lanes().1.is_none());
            // And reaches its out.
            assert_eq!(tl.cursor_item(20 * S), Some((BASE + 60 * S - 1, 0)));
            assert_eq!(tl.bounds().unwrap().end, BASE + 60 * S);
            assert!(tl.cue().is_none());
            assert!(matches!(
                at(cue(FAR + 5 * S), 21 * S),
                Err(CommandError::OutOfRange(_))
            ));
            at(cue(BASE + 20 * S), 22 * S).unwrap();
            player.shutdown();
        }
    }

    #[test]
    fn a_frame_holds_the_instants_of_its_period() {
        let p = 20_000_000;
        assert!(holds(1_000, p, 1_000));
        assert!(holds(1_000, p, 1_000 + p - 1));
        // The next frame has started (beyond the slack).
        assert!(!holds(1_000, p, 1_000 + p + 2_000_000));
        // Captured after the group time: a frame from the future.
        assert!(!holds(1_000 + 5_000_000, p, 1_000));
    }

    // --- the output loop, against a pipeline -------------------------------

    /// One-second segments from `START` on, each the same MPEG-TS object of
    /// 25 frames at 25 fps.
    struct TsSource {
        segs: Vec<Segment>,
        bytes: Vec<u8>,
        codec: Option<String>,
    }

    const START: i64 = 1_000 * S;

    impl TsSource {
        fn new(n: i64, encoder: &str, codec: Option<&str>) -> Arc<Self> {
            let segs = (0..n)
                .map(|i| Segment {
                    start_ns: START + i * S,
                    end_ns: START + (i + 1) * S,
                    ts_offset_ns: 0,
                    object_start_ns: None,
                    object_id: i.to_string(),
                    location: Location::Urls(vec![]),
                })
                .collect();
            Arc::new(Self {
                segs,
                bytes: super::super::decode::tests::test_ts(encoder, 25),
                codec: codec.map(str::to_string),
            })
        }
    }

    #[async_trait::async_trait]
    impl SourceIndex for TsSource {
        fn describe(&self) -> String {
            "test source".into()
        }
        fn may_grow(&self) -> bool {
            false
        }
        async fn info(&self) -> anyhow::Result<super::super::source::SourceInfo> {
            Ok(super::super::source::SourceInfo {
                frame_rate: Some((25, 1)),
                container: Some("video/mp2t".into()),
                codec: self.codec.clone(),
                absolute_time: true,
                audio_ids: None,
            })
        }
        async fn list(&self, start: i64, end: i64) -> anyhow::Result<Vec<Segment>> {
            Ok(self
                .segs
                .iter()
                .filter(|s| s.end_ns > start && s.start_ns < end)
                .cloned()
                .collect())
        }
        async fn first(&self) -> anyhow::Result<Option<Segment>> {
            Ok(self.segs.first().cloned())
        }
        async fn last(&self) -> anyhow::Result<Option<Segment>> {
            Ok(self.segs.last().cloned())
        }
        async fn fetch(&self, _: &Segment) -> anyhow::Result<Vec<u8>> {
            Ok(self.bytes.clone())
        }
    }

    /// A player on `source` feeding `appsrc ! appsink`, the pipeline playing.
    fn run_player(
        source: Arc<TsSource>,
    ) -> (
        Arc<ReplayPlayer>,
        Arc<ReplayTimeline>,
        gst::Pipeline,
        gst_app::AppSink,
    ) {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let appsrc =
            crate::blocks::live_bridge_appsrc(crate::blocks::APPSRC_MAX_BYTES_VIDEO).build();
        let sink = gst_app::AppSink::builder().sync(false).build();
        pipeline
            .add_many([appsrc.upcast_ref::<gst::Element>(), sink.upcast_ref()])
            .unwrap();
        appsrc.link(&sink).unwrap();
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let player = ReplayPlayer::new(
            "p",
            source,
            Arc::clone(&timeline),
            &appsrc,
            2,
            4,
            Output::default(),
            PipelineThreads::Outside,
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        player.start();
        (player, timeline, pipeline, sink)
    }

    /// Offline, each distinct clip source is looked at once, before the
    /// first buffer: the player's own is not opened again, and a source that
    /// two clips share is opened once by the preflight (the second open of
    /// `B` is the switch at the cut, when the clips play). The sources are
    /// opened through the player's opener, so its calls are the preflight's
    /// and the playback's, in order. A preflight per clip would open `B`
    /// twice before the first buffer, and three times in all.
    #[test]
    #[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1499")]
    fn each_clip_source_is_preflighted_once_before_the_first_buffer() {
        use std::sync::atomic::AtomicUsize;
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let appsrc =
            crate::blocks::live_bridge_appsrc(crate::blocks::APPSRC_MAX_BYTES_VIDEO).build();
        // Counts the buffers that reached the output; nothing is held back.
        let pushed = Arc::new(AtomicUsize::new(0));
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .callbacks({
                let pushed = Arc::clone(&pushed);
                gst_app::AppSinkCallbacks::builder()
                    .new_sample(move |s| {
                        let _ = s.pull_sample();
                        pushed.fetch_add(1, Ordering::SeqCst);
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build()
            })
            .build();
        pipeline
            .add_many([appsrc.upcast_ref::<gst::Element>(), sink.upcast_ref()])
            .unwrap();
        appsrc.link(&sink).unwrap();
        // Each open of a source: its uri and the buffers pushed so far.
        let opens: Arc<Mutex<Vec<(String, usize)>>> = Arc::default();
        let b = TsSource::new(4, "x264enc", None);
        let open: Arc<OpenSource> = {
            let opens = Arc::clone(&opens);
            let pushed = Arc::clone(&pushed);
            Arc::new(move |uri: &str| {
                lock(&opens).push((uri.to_string(), pushed.load(Ordering::SeqCst)));
                Ok(OpenedSource {
                    index: b.clone(),
                    uri: uri.to_string(),
                    ident: SourceIdent {
                        source: Some(uri.to_string()),
                        ..Default::default()
                    },
                    media: Default::default(),
                })
            })
        };
        let clip = |from_s: i64, source: Option<&str>| ExportClip {
            clip: Clip {
                in_point: strom_types::replay::ReplayTarget {
                    t: Some((START + from_s * S).to_string()),
                    ..Default::default()
                },
                out: strom_types::replay::ReplayTarget {
                    t: Some((START + (from_s + 1) * S).to_string()),
                    ..Default::default()
                },
                speed: 1.0,
            },
            audio_tracks: None,
            source: source.map(str::to_string),
            video: Default::default(),
            transition: None,
            fade_in_ms: 0,
            fade_out_ms: 0,
        };
        // A is the player's, B is named by two clips.
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let player = ReplayPlayer::new(
            "p",
            TsSource::new(4, "x264enc", None),
            Arc::clone(&timeline),
            &appsrc,
            2,
            4,
            Output {
                clips: vec![clip(0, None), clip(1, Some("B")), clip(2, Some("B"))],
                switching: Some(("A".into(), open)),
                ..Default::default()
            },
            PipelineThreads::Outside,
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        player.start();
        let deadline = Instant::now() + Duration::from_secs(60);
        while pushed.load(Ordering::SeqCst) < 75 {
            assert!(
                Instant::now() < deadline,
                "the export stopped at {} of 75 buffers",
                pushed.load(Ordering::SeqCst)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        player.shutdown();
        pipeline.set_state(gst::State::Null).unwrap();
        let opens = lock(&opens).clone();
        // The preflight opens B once, with nothing pushed yet; playback opens
        // it once more at the cut to the first clip on it, and stays on it
        // for the next. A is never opened: the player has it.
        assert_eq!(
            opens.iter().map(|(u, _)| u.as_str()).collect::<Vec<_>>(),
            ["B", "B"],
            "opens of the sources, in order"
        );
        assert_eq!(opens[0].1, 0, "the preflight opened B after a buffer");
    }

    /// PTS and the TAI reference timestamp of the next output buffer.
    fn next_out(sink: &gst_app::AppSink) -> (i64, Option<i64>, i64) {
        let sample = sink
            .try_pull_sample(gst::ClockTime::from_seconds(10))
            .expect("the output stalled");
        let b = sample.buffer().unwrap();
        let tai = b
            .iter_meta::<gst::ReferenceTimestampMeta>()
            .find(|m| {
                m.reference()
                    .structure(0)
                    .is_some_and(|s| s.name() == "timestamp/x-tai")
            })
            .map(|m| m.timestamp().nseconds() as i64);
        (
            b.pts().unwrap().nseconds() as i64,
            tai,
            b.duration().unwrap().nseconds() as i64,
        )
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1499")]
    fn the_output_runs_on_every_tick_through_play_pause_and_resume() {
        const FD: i64 = 40_000_000;
        let (player, timeline, pipeline, sink) = run_player(TsSource::new(10, "x264enc", None));
        // Paused at the group start until a command: the first frame, held.
        let (mut last_pts, tai, dur) = next_out(&sink);
        assert_eq!(dur, FD);
        assert_eq!(tai, Some(START), "the first frame, stamped with its TAI");
        let play =
            || super::super::timeline::parse_command(serde_json::json!({"cmd": "play"})).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while timeline.apply(play()).is_err() {
            assert!(Instant::now() < deadline, "play was never accepted");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Every buffer one or more whole ticks after the one before (a late
        // tick is skipped, never pushed in a burst), each with a TAI.
        let mut tais = Vec::new();
        for _ in 0..50 {
            let (pts, tai, _) = next_out(&sink);
            let step = pts - last_pts;
            assert!(step >= FD && step % FD == 0, "PTS step {} ns", step);
            last_pts = pts;
            tais.push(tai.expect("every buffer carries its TAI"));
        }
        assert!(tais.windows(2).all(|w| w[0] <= w[1]), "playing forward");
        assert!(
            tais.last().unwrap() - tais[0] >= 25 * FD,
            "the picture moves at speed 1: {} ns over 50 ticks",
            tais.last().unwrap() - tais[0]
        );

        // A pause of the flow: nothing goes out meanwhile, and on resume the
        // ticks go on from the running time where they stopped (the new base
        // time), not after a stall or with a burst of the paused time.
        //
        // The gap between the last PTS before the pause and the first after
        // it may hold only running time that really passed: the lag of the
        // last picture behind the clock, the state changes, and the wait for
        // the first picture after the resume. These are measured, not
        // assumed from the sleep, because on a loaded runner a state change
        // takes tens of milliseconds or more. The paused time (the sleep)
        // must not be in it.
        let running_time = || {
            let now = pipeline
                .clock()
                .expect("a playing pipeline has a clock")
                .time();
            now.nseconds() as i64 - pipeline.base_time().map_or(0, |b| b.nseconds() as i64)
        };
        let rt_at_pause_call = running_time();
        let to_pause = Instant::now();
        pipeline.set_state(gst::State::Paused).unwrap();
        let pause_change_ns = to_pause.elapsed().as_nanos() as i64;
        std::thread::sleep(Duration::from_millis(300));
        // What went out before the pause and was not read yet.
        let mut before = last_pts;
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::ZERO) {
            before = s.buffer().unwrap().pts().unwrap().nseconds() as i64;
        }
        let to_resume = Instant::now();
        pipeline.set_state(gst::State::Playing).unwrap();
        let (pts, tai, _) = next_out(&sink);
        let resume_ns = to_resume.elapsed().as_nanos() as i64;
        assert!(pts > before, "PTS goes on after the pause");
        let lag_ns = (rt_at_pause_call - before).max(0);
        let gap_ns = pts - before;
        // Printed on every run (libtest captures only the print macros, so
        // write to stderr directly) so a passing run shows the numbers.
        {
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "replay pause/resume: lag at pause {} ns, pause state change {} ns, \
                 resume to first picture {} ns, PTS gap {} ns",
                lag_ns,
                pause_change_ns,
                resume_ns,
                gap_ns
            );
        }
        if cfg!(target_os = "macos") {
            // The macOS runner is slow in state changes. Each is capped well
            // under the 300 ms sleep, so a stall cannot absorb a counted pause.
            const STATE_CHANGE_CAP_NS: i64 = 100_000_000;
            assert!(
                pause_change_ns < STATE_CHANGE_CAP_NS,
                "slow state change on the runner: Paused took {} ns (cap {} ns)",
                pause_change_ns,
                STATE_CHANGE_CAP_NS
            );
            assert!(
                resume_ns < STATE_CHANGE_CAP_NS,
                "slow state change on the runner: Playing to first picture took {} ns (cap {} ns)",
                resume_ns,
                STATE_CHANGE_CAP_NS
            );
            // Running time that passed with the flow playing: from the last
            // picture to the pause, and from the resume to the first picture.
            let live_ns = lag_ns + pause_change_ns + resume_ns;
            assert!(
                gap_ns < live_ns + 2 * FD,
                "the paused time is not in the running time: {} ns between the PTS, \
                 of which {} ns could be playing time (lag at the pause {} ns, pause \
                 state change {} ns, resume to first picture {} ns)",
                gap_ns,
                live_ns + 2 * FD,
                lag_ns,
                pause_change_ns,
                resume_ns
            );
        } else {
            assert!(
                gap_ns < 250_000_000,
                "the paused time is not in the running time: {} ns",
                gap_ns
            );
        }
        assert!(tai.is_some());
        let mut last = pts;
        for _ in 0..10 {
            let (pts, _, _) = next_out(&sink);
            assert!(pts - last >= FD && (pts - last) % FD == 0);
            last = pts;
        }
        player.shutdown();
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// The error a flow gets from its pipeline's bus within 10 s.
    fn flow_error(pipeline: &gst::Pipeline) -> Option<String> {
        let msg = pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Error])?;
        match msg.view() {
            gst::MessageView::Error(e) => Some(e.error().to_string()),
            _ => None,
        }
    }

    #[test]
    fn a_source_in_a_codec_replay_cannot_decode_fails_the_flow() {
        // Said by the index.
        let (player, _, pipeline, _) = run_player(TsSource::new(3, "x265enc", Some("video/h265")));
        let e = flow_error(&pipeline).expect("the flow fails");
        assert!(e.contains("video/h265"), "names the codec: {}", e);
        player.shutdown();
        pipeline.set_state(gst::State::Null).unwrap();

        // Found by the demux of the first segment (the index does not say).
        let (player, _, pipeline, _) = run_player(TsSource::new(3, "x265enc", None));
        let e = flow_error(&pipeline).expect("the flow fails");
        assert!(e.contains("video/x-h265"), "names the codec: {}", e);
        player.shutdown();
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
