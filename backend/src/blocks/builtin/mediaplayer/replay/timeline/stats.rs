//! What one player of a replay group knows and reports: its source's extent,
//! grid and index, what it pushed, its counters, and its configuration.
//!
//! Times stored here are the source's own (TAMS) times. The accessors that
//! say "group" move them by the offset onto the group's axis: the shown
//! source's (the flow's `source_offsets_ms`), else the player's `offset_ms`.

use super::super::grid::FrameGrid;
use super::super::source_offsets;
use super::switch::SourceControl;
use super::{lock, TimeDomain, UNKNOWN};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use strom_types::replay::{ReplayJogGrid, ReplayReady};
use strom_types::FlowId;

/// Consecutive in-sync ticks before an angle counts as ready (decoding keeps
/// up with play).
pub const READY_TICKS: u64 = 10;

/// How a group starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartMode {
    /// Paused at the start of the media.
    #[default]
    Paused,
    /// Live as soon as the group is ready.
    Live,
}

/// Which source a player shows, for discovery and the state. Without
/// credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceIdent {
    /// The source URI.
    pub source: Option<String>,
    /// The source's own id (TAMS flow id, directory name).
    pub source_id: Option<String>,
    /// The store the source is in.
    pub store: Option<String>,
}

/// A player's replay properties and identity, as built. The source can
/// change during the run ([`PlayerStats::source_ident`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerConfig {
    /// The block's name in the flow.
    pub name: Option<String>,
    /// The source URI without credentials.
    pub source: Option<String>,
    /// The source's own id (TAMS flow id, directory name).
    pub source_id: Option<String>,
    /// The store the source is in, without credentials.
    pub store: Option<String>,
    pub follow_live: bool,
    pub jog_grid: ReplayJogGrid,
    pub start_mode: StartMode,
    /// `None`: computed from the live edge's steps.
    pub live_margin_ms: Option<u64>,
    /// The player's own trim (`offset_ms`): the source's media sits this
    /// much later on the group's axis. Only for a source the flow gives no
    /// offset of its own (`source_offsets_ms`).
    pub offset_ns: i64,
    /// The flow the player is in, for its sources' offsets.
    pub flow_id: Option<FlowId>,
}

impl Default for PlayerConfig {
    fn default() -> Self {
        Self {
            name: None,
            source: None,
            source_id: None,
            store: None,
            follow_live: true,
            jog_grid: ReplayJogGrid::Source,
            start_mode: StartMode::Paused,
            live_margin_ms: None,
            offset_ns: 0,
            flow_id: None,
        }
    }
}

/// What a player's index knows (see `cache::Coverage`): the TAI ranges it
/// has listed, and the holes in the source it has listed from end to end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexView {
    pub listed: Vec<(i64, i64)>,
    pub gaps: Vec<(i64, i64)>,
}

/// Decodes kept per player in [`PlayerStats`]' log.
const DECODE_LOG: usize = 16;

/// Most short segments kept per player in [`PlayerStats`].
const HELD_LOG: usize = 64;

/// Output frames an export held because a segment gave fewer frames than its
/// timerange.
#[derive(Debug, Clone)]
pub struct HeldRecord {
    /// The segment's start, source time.
    pub segment: i64,
    /// The group time of the first held frame.
    pub at: i64,
    pub frames: u64,
}

/// One segment decode, for diagnostics.
#[derive(Debug, Clone)]
pub struct DecodeRecord {
    /// The segment's TAI range, `[start, end)`.
    pub start_ns: i64,
    pub end_ns: i64,
    /// Wall time of the decode, ms.
    pub ms: u64,
    /// Frames the decoder gave, before they were placed.
    pub decoded: usize,
    /// Frames placed on the player's grid.
    pub frames: usize,
    /// Why the segment gave no usable frames.
    pub error: Option<String>,
}

/// An incoming source: its identity, its media (source time), and whether a
/// queued clip brought it.
type Incoming = (SourceIdent, (i64, i64), bool);

/// The pictures a player stores and its decoders' pool buffers (#2117).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureFigures {
    /// Pictures stored.
    pub pictures: u64,
    /// Buffers in the decode workers' pools.
    pub pool_buffers: u64,
    /// Those of them that hold no picture of the player.
    pub spare_buffers: u64,
    /// Buffers of closed decoders' pools that still exist.
    pub closed_pool_buffers: u64,
    /// Those of them that hold no picture of the player.
    pub closed_spare_buffers: u64,
    /// The bytes of `closed_pool_buffers`.
    pub closed_pool_bytes: u64,
}

/// Counts a player's [`PictureFigures`] when asked. It must hold no strong
/// reference to a GStreamer object.
pub type PictureCount = Box<dyn Fn() -> PictureFigures + Send + Sync>;

/// State and telemetry of one player in the group.
pub struct PlayerStats {
    pub block_id: String,
    /// The player has an audio output (`audio` on, real time): it appears in
    /// the state's `audio_levels`.
    pub has_audio: AtomicBool,
    /// Level of the audio pushed (tick thread writes).
    pub audio_levels: super::super::audio::AudioLevels,
    /// The labels of the audio tracks the player found in its source, one per
    /// track (`None` where the source gives none). The length is the count.
    pub audio_track_labels: Mutex<Vec<Option<String>>>,
    pub config: PlayerConfig,
    /// TAI extent of the player's source, `[start, end)` (source time).
    pub start_tai: AtomicI64,
    pub end_tai: AtomicI64,
    /// The player's own frame grid (its source's rate, anchored on its media).
    grid: Mutex<Option<FrameGrid>>,
    /// Output rate as `(n, d)`: configured, or once the output runs.
    output_rate: Mutex<Option<(u32, u32)>>,
    /// Absolute frame (own grid, nearest) last pushed.
    pub shown_frame: AtomicI64,
    /// The own TAI of the frame last pushed (see `decode::map_to_grid`): it
    /// can sit off the player's grid when the source changed its phase.
    pub shown_tai: AtomicI64,
    /// The last tick found the frame that holds its time.
    pub in_sync: AtomicBool,
    /// Consecutive in-sync ticks, and whether decoding has kept up once.
    sync_run: AtomicU64,
    warm: AtomicBool,
    /// The hole of the recording the last tick's time was in, `[start, end)`.
    gap_now: Mutex<Option<(i64, i64)>>,
    /// Group time the last tick asked for.
    pub wanted_tai: AtomicI64,
    /// Frame number read from the pushed picture's bitstrip (diagnostics).
    pub strip_frame: AtomicI64,
    /// Pushed pictures whose bitstrip differs from their timeline frame.
    pub strip_mismatches: AtomicU64,
    /// Burned-in UTC (µs) read from the last new pushed picture (diagnostics).
    pub code_utc_us: AtomicI64,
    /// New pushed pictures whose burned-in time was read, and those whose time
    /// does not hold the group time of their tick (a wrong source frame).
    pub time_checked: AtomicU64,
    pub time_errors: AtomicU64,
    /// Ticks that pushed the same source frame as the tick before, and source
    /// frames jumped over between consecutive ticks (speed vs output rate).
    pub repeated_ticks: AtomicU64,
    pub skipped_frames: AtomicU64,
    pub misses: AtomicU64,
    pub late_ticks: AtomicU64,
    /// Video transitions played as a cut because their pictures were late.
    pub transitions_given_up: AtomicU64,
    pub index_segments: AtomicU64,
    pub fetched_segments: AtomicU64,
    pub fetches: AtomicU64,
    pub fetch_errors: AtomicU64,
    /// Segments a fetch found deleted from the store (retention).
    pub gone_segments: AtomicU64,
    pub last_fetch_ms: AtomicU64,
    pub cached_segments: AtomicU64,
    pub decodes: AtomicU64,
    pub last_decode_ms: AtomicU64,
    /// Decodes that gave no usable frames, and the time spent in successful
    /// decodes (sum and longest), ms.
    pub decode_failures: AtomicU64,
    pub(super) decode_ms_total: AtomicU64,
    pub(super) decode_ms_max: AtomicU64,
    /// The decoder element and the number of decode workers.
    pub(super) decoder: Mutex<Option<(String, usize)>>,
    /// The short segments of an export, at most [`HELD_LOG`].
    held: Mutex<Vec<HeldRecord>>,
    /// The latest decodes, oldest first (diagnostics).
    pub(super) decode_log: Mutex<std::collections::VecDeque<DecodeRecord>>,
    /// No frame rate is known: none in the index, the stream's caps or its
    /// timestamps. Nothing can be placed on the timeline until one is.
    pub frame_rate_missing: AtomicBool,
    /// [`TimeDomain`] of the source, as u8.
    time_domain: AtomicU8,
    /// Duration of the source's newest segment, ns, or [`UNKNOWN`]: the step
    /// its live edge makes.
    segment_ns: AtomicI64,
    index_view: Mutex<IndexView>,
    /// The source shown now (the build's, or the last one switched to).
    ident: Mutex<SourceIdent>,
    /// The trim of the source shown now, ns ([`Self::refresh_offset`]).
    offset_ns: AtomicI64,
    /// The source being switched to, without credentials.
    pending_source: Mutex<Option<String>>,
    /// The source a `cue {source}` or a queued clip is moving the angle to,
    /// its media (source time), and whether a queued clip brought it: counted
    /// in the group's range until the player shows that source or gives it
    /// up, and for a queued clip no longer than the clip plays.
    incoming: Mutex<Option<Incoming>>,
    /// The player, for a source switch; `None` for a player that cannot
    /// switch (an export, a test).
    control: Mutex<Option<Weak<dyn SourceControl>>>,
    /// Set by the player; empty for stats no player counts for (a source
    /// being switched to, a test).
    picture_count: OnceLock<PictureCount>,
    /// The player's default decoded budget, bytes. Set by the player.
    default_decoded_budget: OnceLock<u64>,
    /// The `decoded_budget` command's budget, MiB, or [`NO_BUDGET`].
    decoded_budget_override_mb: AtomicU64,
}

/// No `decoded_budget` command is in force.
const NO_BUDGET: u64 = u64::MAX;

impl PlayerStats {
    /// The player decoded a segment with `count` audio tracks. The labels
    /// stay as they were for the tracks that were there, and are `None` for
    /// new ones.
    pub fn note_audio_tracks(&self, count: usize) {
        lock(&self.audio_track_labels).resize(count, None);
    }

    /// The labels of the tracks the source names (see
    /// [`TrackIds::label`](super::super::track_ids::TrackIds::label)), for
    /// the tracks found. A track the source names no label for keeps its.
    pub fn note_audio_labels(&self, ids: &super::super::track_ids::TrackIds) {
        for (k, slot) in lock(&self.audio_track_labels).iter_mut().enumerate() {
            if let Some(l) = ids.label(k) {
                *slot = Some(l.to_string());
            }
        }
    }

    pub fn new(block_id: &str) -> Self {
        Self::with_config(block_id, PlayerConfig::default())
    }

    pub fn with_config(block_id: &str, config: PlayerConfig) -> Self {
        let ident = SourceIdent {
            source: config.source.clone(),
            source_id: config.source_id.clone(),
            store: config.store.clone(),
        };
        let offset_ns = source_offsets::lookup(config.flow_id, &ident).unwrap_or(config.offset_ns);
        Self {
            block_id: block_id.to_string(),
            has_audio: AtomicBool::new(false),
            audio_levels: Default::default(),
            audio_track_labels: Mutex::new(Vec::new()),
            ident: Mutex::new(ident),
            offset_ns: AtomicI64::new(offset_ns),
            pending_source: Mutex::new(None),
            incoming: Mutex::new(None),
            control: Mutex::new(None),
            picture_count: OnceLock::new(),
            default_decoded_budget: OnceLock::new(),
            decoded_budget_override_mb: AtomicU64::new(NO_BUDGET),
            config,
            start_tai: AtomicI64::new(UNKNOWN),
            end_tai: AtomicI64::new(UNKNOWN),
            grid: Mutex::new(None),
            output_rate: Mutex::new(None),
            shown_frame: AtomicI64::new(UNKNOWN),
            shown_tai: AtomicI64::new(UNKNOWN),
            in_sync: AtomicBool::new(false),
            sync_run: AtomicU64::new(0),
            warm: AtomicBool::new(false),
            gap_now: Mutex::new(None),
            wanted_tai: AtomicI64::new(UNKNOWN),
            strip_frame: AtomicI64::new(-1),
            strip_mismatches: AtomicU64::new(0),
            code_utc_us: AtomicI64::new(-1),
            time_checked: AtomicU64::new(0),
            time_errors: AtomicU64::new(0),
            repeated_ticks: AtomicU64::new(0),
            skipped_frames: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            late_ticks: AtomicU64::new(0),
            transitions_given_up: AtomicU64::new(0),
            index_segments: AtomicU64::new(0),
            fetched_segments: AtomicU64::new(0),
            fetches: AtomicU64::new(0),
            fetch_errors: AtomicU64::new(0),
            gone_segments: AtomicU64::new(0),
            last_fetch_ms: AtomicU64::new(0),
            cached_segments: AtomicU64::new(0),
            decodes: AtomicU64::new(0),
            last_decode_ms: AtomicU64::new(0),
            decode_failures: AtomicU64::new(0),
            decode_ms_total: AtomicU64::new(0),
            decode_ms_max: AtomicU64::new(0),
            decoder: Mutex::new(None),
            held: Mutex::new(Vec::new()),
            decode_log: Mutex::new(std::collections::VecDeque::new()),
            frame_rate_missing: AtomicBool::new(false),
            time_domain: AtomicU8::new(TimeDomain::Unknown as u8),
            segment_ns: AtomicI64::new(UNKNOWN),
            index_view: Mutex::new(IndexView::default()),
        }
    }

    /// Who counts this player's pictures.
    pub fn set_picture_count(&self, count: PictureCount) {
        let _ = self.picture_count.set(count);
    }

    /// The budget the player has without a command, bytes.
    pub fn set_default_decoded_budget(&self, bytes: u64) {
        let _ = self.default_decoded_budget.set(bytes);
    }

    /// The `decoded_budget` command: `mb` MiB, or `None` for the default.
    pub fn set_decoded_budget_mb(&self, mb: Option<u64>) {
        self.decoded_budget_override_mb
            .store(mb.unwrap_or(NO_BUDGET), Ordering::Relaxed);
    }

    /// The command's decoded budget, bytes, else `default`. One atomic load:
    /// the scheduler asks on every pass.
    pub fn decoded_budget_or(&self, default: u64) -> u64 {
        match self.decoded_budget_override_mb.load(Ordering::Relaxed) {
            NO_BUDGET => default,
            mb => mb.saturating_mul(1 << 20),
        }
    }

    /// The decoded budget in use, MiB; `None` when no player or command set
    /// one.
    pub fn decoded_budget_mb(&self) -> Option<u64> {
        match self.decoded_budget_override_mb.load(Ordering::Relaxed) {
            NO_BUDGET => self.default_decoded_budget.get().map(|b| b >> 20),
            mb => Some(mb),
        }
    }

    /// The player's pictures and pool buffers now.
    pub fn picture_figures(&self) -> Option<PictureFigures> {
        self.picture_count.get().map(|count| count())
    }

    /// The trim, ns: source time + offset = group time.
    pub fn offset_ns(&self) -> i64 {
        self.offset_ns.load(Ordering::Relaxed)
    }

    /// Resolve the trim again for the source shown now: the flow's offset
    /// for it, else the player's own. After a source switch, and when the
    /// flow's offsets change.
    pub fn refresh_offset(&self) {
        let o = source_offsets::lookup(self.config.flow_id, &lock(&self.ident))
            .unwrap_or(self.config.offset_ns);
        self.offset_ns.store(o, Ordering::Relaxed);
    }

    /// The source shown now.
    pub fn source_ident(&self) -> SourceIdent {
        lock(&self.ident).clone()
    }

    pub fn pending_source(&self) -> Option<String> {
        lock(&self.pending_source).clone()
    }

    pub fn set_pending_source(&self, source: Option<String>) {
        *lock(&self.pending_source) = source;
    }

    /// A source time range of the source `ident` on the group's axis, with
    /// that source's trim.
    pub fn group_extent_of(&self, ident: &SourceIdent, (s, e): (i64, i64)) -> (i64, i64) {
        let o = source_offsets::lookup(self.config.flow_id, ident).unwrap_or(self.config.offset_ns);
        (s.saturating_add(o), e.saturating_add(o))
    }

    /// Set (or forget) the source a switch is moving the angle to, and its
    /// media.
    pub fn set_incoming(&self, incoming: Option<(SourceIdent, (i64, i64))>) {
        *lock(&self.incoming) = incoming.map(|(ident, media)| (ident, media, false));
    }

    /// The queued clip starting now brings this source and its media.
    pub fn set_clip_incoming(&self, ident: SourceIdent, media: (i64, i64)) {
        *lock(&self.incoming) = Some((ident, media, true));
    }

    /// Forget the media a queued clip brought, unless it is of the source
    /// shown. `true` when there was some to forget.
    pub fn drop_unshown_clip(&self) -> bool {
        let shown = self.source_ident();
        lock(&self.incoming)
            .take_if(|(ident, _, clip)| *clip && *ident != shown)
            .is_some()
    }

    /// Forget the source the angle is moving to (only if it is `only`, when
    /// given). Returns the media it had, on the group's axis.
    pub fn take_incoming(&self, only: Option<&SourceIdent>) -> Option<(i64, i64)> {
        let (ident, media, _) =
            lock(&self.incoming).take_if(|(i, ..)| only.is_none_or(|o| o == i))?;
        Some(self.group_extent_of(&ident, media))
    }

    /// What the angle adds to the group's range: its extent, and while it
    /// moves to another source, that source's too.
    pub fn bounds_extent(&self) -> Option<(i64, i64)> {
        let own = self.extent();
        let incoming = lock(&self.incoming).clone();
        let Some((ident, media, _)) = incoming else {
            return own;
        };
        let (s, e) = self.group_extent_of(&ident, media);
        Some(own.map_or((s, e), |(os, oe)| (os.min(s), oe.max(e))))
    }

    /// [`Self::bounds_extent`] without the media a queued clip brought of a
    /// source the angle does not show.
    pub fn shown_extent(&self) -> Option<(i64, i64)> {
        let shown = self.source_ident();
        let unshown = lock(&self.incoming)
            .as_ref()
            .is_some_and(|(ident, _, clip)| *clip && *ident != shown);
        if unshown {
            self.extent()
        } else {
            self.bounds_extent()
        }
    }

    /// Who switches this player's source.
    pub fn set_control(&self, control: Weak<dyn SourceControl>) {
        *lock(&self.control) = Some(control);
    }

    pub fn control(&self) -> Option<Arc<dyn SourceControl>> {
        lock(&self.control).as_ref().and_then(|w| w.upgrade())
    }

    /// Take over what `from` (the stats a new source was read into) knows
    /// about its source: identity, extent, grid, time domain and index; the
    /// trim is the new source's. The counters stay: they are the player's.
    pub fn adopt_source(&self, from: &PlayerStats, ident: SourceIdent) {
        *lock(&self.ident) = ident.clone();
        self.refresh_offset();
        self.start_tai
            .store(from.start_tai.load(Ordering::Relaxed), Ordering::Relaxed);
        self.end_tai
            .store(from.end_tai.load(Ordering::Relaxed), Ordering::Relaxed);
        *lock(&self.grid) = from.grid();
        self.time_domain
            .store(from.time_domain.load(Ordering::Relaxed), Ordering::Relaxed);
        self.segment_ns
            .store(from.segment_ns.load(Ordering::Relaxed), Ordering::Relaxed);
        *lock(&self.index_view) = from.index_view();
        self.frame_rate_missing.store(
            from.frame_rate_missing.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        *lock(&self.gap_now) = None;
        *lock(&self.pending_source) = None;
        // The extent is the new source's own from here on. Until it is known,
        // what was read for the command stands in for it.
        if from.source_extent().is_some() {
            self.take_incoming(Some(&ident));
        }
    }

    pub fn set_time_domain(&self, d: TimeDomain) {
        self.time_domain.store(d as u8, Ordering::Relaxed);
    }

    pub fn time_domain(&self) -> TimeDomain {
        TimeDomain::from_u8(self.time_domain.load(Ordering::Relaxed))
    }

    /// The source's extent, source time.
    pub fn source_extent(&self) -> Option<(i64, i64)> {
        let s = self.start_tai.load(Ordering::Relaxed);
        let e = self.end_tai.load(Ordering::Relaxed);
        (s != UNKNOWN && e != UNKNOWN && e > s).then_some((s, e))
    }

    /// Where the buffer starts now on the group's axis: the first media the
    /// store still has (it follows retention).
    pub fn available_from(&self) -> Option<i64> {
        self.extent().map(|(s, _)| s)
    }

    /// The extent on the group's axis.
    pub fn extent(&self) -> Option<(i64, i64)> {
        let o = self.offset_ns();
        self.source_extent()
            .map(|(s, e)| (s.saturating_add(o), e.saturating_add(o)))
    }

    /// The player's frame grid in source time, once its frame rate is known.
    pub fn grid(&self) -> Option<FrameGrid> {
        *lock(&self.grid)
    }

    /// The player's frame grid on the group's axis.
    pub fn group_grid(&self) -> Option<FrameGrid> {
        let g = self.grid()?;
        if self.offset_ns() == 0 {
            return Some(g);
        }
        FrameGrid::new(
            g.fps_n,
            g.fps_d,
            g.phase_ns.saturating_add(self.offset_ns()),
        )
    }

    /// Set the player's grid from its source's frame rate, anchored at an
    /// instant of its media, unless already set. Returns the grid in use.
    pub fn init_grid(&self, fps_n: u32, fps_d: u32, anchor_tai_ns: i64) -> Option<FrameGrid> {
        let mut g = lock(&self.grid);
        if g.is_none() {
            *g = FrameGrid::new(fps_n, fps_d, anchor_tai_ns);
        }
        *g
    }

    /// The decoder element and how many workers decode for the player.
    pub fn set_decoder(&self, name: &str, workers: usize) {
        *lock(&self.decoder) = Some((name.to_string(), workers));
    }

    /// The recent decodes in a line: per segment, the frames decoded and
    /// those placed (for an error that names what a lane lacks).
    pub fn describe_decodes(&self) -> String {
        let log = lock(&self.decode_log);
        let items: Vec<String> = log
            .iter()
            .map(|r| {
                format!(
                    "{} decoded {} placed {}{}",
                    super::tai_string(r.start_ns),
                    r.decoded,
                    r.frames,
                    r.error
                        .as_ref()
                        .map_or(String::new(), |e| format!(" ({})", e))
                )
            })
            .collect();
        items.join(", ")
    }

    /// One segment decoded (or failed to), for the counters and the log.
    pub fn note_decode(&self, rec: DecodeRecord) {
        if rec.error.is_some() {
            self.decode_failures.fetch_add(1, Ordering::Relaxed);
        } else {
            self.decodes.fetch_add(1, Ordering::Relaxed);
            self.last_decode_ms.store(rec.ms, Ordering::Relaxed);
            self.decode_ms_total.fetch_add(rec.ms, Ordering::Relaxed);
            self.decode_ms_max.fetch_max(rec.ms, Ordering::Relaxed);
        }
        let mut log = lock(&self.decode_log);
        if log.len() >= DECODE_LOG {
            log.pop_front();
        }
        log.push_back(rec);
    }

    /// One output tick: whether it found the frame that holds its time
    /// `wanted` (source time). [`READY_TICKS`] in a row make the angle ready
    /// for the run; a tick at a time the source has no media for (another
    /// angle starts earlier) has nothing to decode and counts as in time.
    pub fn note_tick(&self, in_sync: bool, wanted: Option<i64>) {
        self.in_sync.store(in_sync, Ordering::Relaxed);
        let no_media = match (wanted, self.source_extent()) {
            (Some(t), Some((s, e))) => t < s || t >= e,
            _ => false,
        };
        if in_sync || no_media {
            if self.sync_run.fetch_add(1, Ordering::Relaxed) + 1 >= READY_TICKS {
                self.warm.store(true, Ordering::Relaxed);
            }
        } else {
            self.sync_run.store(0, Ordering::Relaxed);
        }
    }

    /// Indexing until the extent is known, warming until decoding has kept
    /// up, then ready for the run.
    pub fn ready(&self) -> ReplayReady {
        if self.source_extent().is_none() {
            ReplayReady::Indexing
        } else if self.warm.load(Ordering::Relaxed) {
            ReplayReady::Ready
        } else {
            ReplayReady::Warming
        }
    }

    /// The duration of the source's newest segment.
    pub fn set_segment_ns(&self, ns: i64) {
        self.segment_ns.store(ns, Ordering::Relaxed);
    }

    /// The duration of the source's newest segment, if known.
    pub fn segment_ns(&self) -> Option<i64> {
        let v = self.segment_ns.load(Ordering::Relaxed);
        (v != UNKNOWN && v > 0).then_some(v)
    }

    pub fn set_index_view(&self, v: IndexView) {
        *lock(&self.index_view) = v;
    }

    /// The index view, source time.
    pub fn index_view(&self) -> IndexView {
        lock(&self.index_view).clone()
    }

    /// The index view on the group's axis.
    pub fn group_index_view(&self) -> IndexView {
        let o = self.offset_ns();
        let v = self.index_view();
        let shift = |r: Vec<(i64, i64)>| {
            r.into_iter()
                .map(|(s, e)| (s.saturating_add(o), e.saturating_add(o)))
                .collect()
        };
        IndexView {
            listed: shift(v.listed),
            gaps: shift(v.gaps),
        }
    }

    /// A cheap summary of the holes, to notice when they change.
    pub(super) fn gaps_signature(&self) -> u64 {
        let v = lock(&self.index_view);
        v.gaps.iter().fold(v.gaps.len() as u64, |h, &(s, e)| {
            h.wrapping_mul(1_000_003)
                .wrapping_add(s as u64)
                .wrapping_mul(1_000_003)
                .wrapping_add(e as u64)
        })
    }

    /// An output frame at group time `at` was held for the segment starting
    /// at `segment`.
    pub fn note_held(&self, segment: i64, at: i64) {
        let mut held = lock(&self.held);
        if let Some(h) = held.iter_mut().find(|h| h.segment == segment) {
            h.frames += 1;
        } else if held.len() < HELD_LOG {
            held.push(HeldRecord {
                segment,
                at,
                frames: 1,
            });
        }
    }

    /// The short segments of the export, in the order met.
    pub fn held_frames(&self) -> Vec<HeldRecord> {
        lock(&self.held).clone()
    }

    pub fn set_gap(&self, gap: Option<(i64, i64)>) {
        *lock(&self.gap_now) = gap;
    }

    /// The hole the last tick was in, on the group's axis.
    pub fn group_gap(&self) -> Option<(i64, i64)> {
        let o = self.offset_ns();
        lock(&self.gap_now).map(|(s, e)| (s.saturating_add(o), e.saturating_add(o)))
    }

    pub fn set_output_rate(&self, fps_n: u32, fps_d: u32) {
        *lock(&self.output_rate) = Some((fps_n, fps_d));
    }

    pub fn output_rate(&self) -> Option<(u32, u32)> {
        *lock(&self.output_rate)
    }

    /// The rate the output runs (or will run) at: configured, else the
    /// source's own.
    pub fn effective_output_rate(&self) -> Option<(u32, u32)> {
        self.output_rate()
            .or_else(|| self.grid().map(|g| (g.fps_n, g.fps_d)))
    }

    /// The source frame last pushed, its own time on the group's axis.
    pub fn shown_group_tai(&self) -> Option<i64> {
        let t = self.shown_tai.load(Ordering::Relaxed);
        (t != UNKNOWN).then(|| t.saturating_add(self.offset_ns()))
    }
}
