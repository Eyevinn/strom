//! Source switching (`cue {source}`, `source`) and the next clip of the
//! queue (`cue_next`): the [`Lane`] behind the player, one per source, and
//! how a switch settles. The player keeps its decoders and output; a switch
//! puts a second lane beside the first, and the tick shows it once it has
//! the picture. For a queued clip the second lane is fetched and decoded at
//! the clip's in point while the current clip plays (with the clip's source
//! for the angle it names, else the source shown), and the tick shows it
//! from the tick the queue starts the clip on.

use super::holding::Parked;
use super::release::Counted;
use super::*;
use crate::blocks::builtin::mediaplayer::replay::timeline::SourceMedia;
use std::collections::VecDeque;

/// Longest a source switch waits for the new source's first picture before
/// it gives up and stays on the old source.
pub const SWITCH_TIMEOUT: Duration = Duration::from_secs(10);

/// How many ended decodes a lane remembers, for the log of a standstill.
const ENDED_KEPT: usize = 8;

/// The decode of one segment, for the log of a standstill (#1865).
#[derive(Clone, Copy)]
pub(super) struct Decode {
    /// Where the segment ends.
    end_ns: i64,
    asked: Instant,
    /// When a worker took it.
    started: Option<Instant>,
    ended: Option<Instant>,
}

impl Decode {
    /// Sent to the workers at `asked`.
    pub(super) fn asked(end_ns: i64, asked: Instant) -> Self {
        Self {
            end_ns,
            asked,
            started: None,
            ended: None,
        }
    }

    fn describe(&self, now: Instant) -> String {
        let ago = |at: Instant| now.saturating_duration_since(at).as_millis();
        match (self.started, self.ended) {
            (None, _) => format!("queued for a worker, asked {} ms ago", ago(self.asked)),
            (Some(started), None) => format!(
                "decoding for {} ms, asked {} ms ago",
                ago(started),
                ago(self.asked)
            ),
            (Some(started), Some(ended)) => format!(
                "decode ended {} ms ago, begun {} ms ago, asked {} ms ago",
                ago(ended),
                ago(started),
                ago(self.asked)
            ),
        }
    }
}

/// One source behind the player: its index and fetched bytes, and the
/// frames decoded from it. A player has one, and a second while it switches
/// source: the new one is fetched and decoded at the cursor while the old
/// one stays, so a switch that fails goes back to it at once. Each has its
/// own frame store; while there are two, each gets half the decoded budget
/// (and at least [`MIN_DECODED_SEGMENTS`]).
pub(super) struct Lane {
    pub(super) fetcher: Arc<Fetcher>,
    /// Stops this lane's fetcher (the player's stop stops every lane).
    pub(super) stop: Arc<AtomicBool>,
    pub(super) decoded: Mutex<FrameStore>,
    /// Signalled when frames are added to `decoded` (an offline tick waits
    /// on it).
    pub(super) frame_ready: Condvar,
    /// The segments sent to the workers, by start.
    pub(super) inflight: Mutex<HashMap<i64, Decode>>,
    /// The latest [`ENDED_KEPT`] decodes that ended. Locked after
    /// `inflight`.
    ended: Mutex<VecDeque<(i64, Decode)>>,
    /// Segments whose decode failed (or gave no frames), retried with backoff.
    pub(super) failed: Mutex<Backoff<i64>>,
    /// The URI as given (may carry credentials: never shown or logged).
    pub(super) uri: Option<String>,
    pub(super) ident: SourceIdent,
    /// Why the source cannot be shown, found while decoding it.
    pub(super) error: Mutex<Option<String>>,
    /// The layout (memory, format, size, interlacing) this source decodes
    /// to, from its first decoded segment. Sources of different sizes may
    /// take turns on one player: the output follows the lane shown.
    pub(super) caps: Mutex<Option<gst::Caps>>,
    pub(super) created: Instant,
    /// The `client_ref` of the command that switched to it.
    pub(super) client_ref: Option<String>,
    /// The queued clip the lane is prepared for (its `seq`), 0 for a
    /// switch.
    pub(super) item: u64,
    /// A switch of source the client hears about (`source_changed`,
    /// `source_failed`, `pending_source`): a switch, or a queued clip with
    /// another source for this angle. Not a queued clip's lane on the
    /// source shown.
    pub(super) announce: bool,
    /// Whether the audio tracks beyond the limit were logged for this
    /// source (once per source, not per segment).
    pub(super) audio_discard_logged: AtomicBool,
    /// Whether the tracks without a track pad were logged for this source
    /// (once per source).
    pub(super) extra_tracks_logged: AtomicBool,
    /// Whether the fall back to pad order for the audio tracks was logged for
    /// this source (once per source).
    pub(super) audio_ids_logged: AtomicBool,
}

impl Lane {
    pub(super) fn new(
        fetcher: Fetcher,
        uri: Option<String>,
        ident: SourceIdent,
        client_ref: Option<String>,
        item: u64,
        announce: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            fetcher: Arc::new(fetcher),
            stop: Arc::new(AtomicBool::new(false)),
            decoded: Mutex::new(FrameStore::default()),
            frame_ready: Condvar::new(),
            inflight: Mutex::new(HashMap::new()),
            ended: Mutex::new(VecDeque::new()),
            failed: Mutex::new(Backoff::new(
                Duration::from_millis(250),
                Duration::from_secs(10),
            )),
            uri,
            ident,
            error: Mutex::new(None),
            caps: Mutex::new(None),
            created: Instant::now(),
            client_ref,
            item,
            announce,
            audio_discard_logged: AtomicBool::new(false),
            extra_tracks_logged: AtomicBool::new(false),
            audio_ids_logged: AtomicBool::new(false),
        })
    }

    /// A worker took the segment starting at `start_ns`.
    pub(super) fn decode_started(&self, start_ns: i64, at: Instant) {
        if let Some(d) = lock(&self.inflight).get_mut(&start_ns) {
            d.started = Some(at);
        }
    }

    /// The decode of the segment starting at `start_ns` is over.
    pub(super) fn decode_ended(&self, start_ns: i64, at: Instant) {
        let mut inflight = lock(&self.inflight);
        let Some(mut d) = inflight.remove(&start_ns) else {
            return;
        };
        d.ended = Some(at);
        let mut ended = lock(&self.ended);
        if ended.len() == ENDED_KEPT {
            ended.pop_front();
        }
        ended.push_back((start_ns, d));
    }

    /// For the log: where the decode of the segment holding `t`, in the
    /// source's own time, stands.
    pub(super) fn doing(&self, t: i64, now: Instant) -> String {
        let inflight = lock(&self.inflight);
        let ended = lock(&self.ended);
        let holds = |(start, d): &(i64, Decode)| *start <= t && t < d.end_ns;
        let found = inflight
            .iter()
            .map(|(start, d)| (*start, *d))
            .find(holds)
            .or_else(|| ended.iter().rev().copied().find(holds));
        match found {
            Some((_, d)) => format!("its segment: {}", d.describe(now)),
            None => format!(
                "its segment: not asked for, or not among the last {} decodes",
                ENDED_KEPT
            ),
        }
    }

    pub(super) fn store(&self) -> &SegmentStore {
        &self.fetcher.store
    }

    /// The stats the lane reports to: the player's for the lane shown, its
    /// own for a source being switched to.
    pub(super) fn stats(&self) -> Arc<PlayerStats> {
        self.fetcher.stats()
    }

    pub(super) fn spawn(&self) {
        Arc::clone(&self.fetcher).spawn(Arc::clone(&self.stop));
    }

    pub(super) fn halt(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub(super) fn error(&self) -> Option<String> {
        lock(&self.error).clone().or_else(|| self.fetcher.error())
    }
}

/// What an offline preflight found out about a source at a clip's in point.
pub(super) struct SourceFacts {
    /// The layout (size, format, memory) its pictures decode to.
    pub(super) caps: gst::Caps,
    /// The source's audio tracks (see `preflight_audio_tracks`); 0 when it
    /// has none or they were not asked for.
    pub(super) audio_tracks: usize,
}

/// The source shown, and the one being switched to.
pub(super) struct Lanes {
    pub(super) current: Arc<Lane>,
    pub(super) pending: Option<Arc<Lane>>,
}

/// Where a source switch stands at a tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Settle {
    /// No switch.
    None,
    /// The new source has the picture: it is shown from this tick on. With
    /// the number of the old lane's pictures handed to the release thread.
    Committed(usize),
    /// Waiting for the new source's picture: hold the last one.
    Waiting,
}

impl ReplayPlayer {
    // --- source switch ------------------------------------------------------

    /// Where a switch stands for the tick that wants group time `want`:
    /// shows the new source once it has the picture (or has none to show
    /// there), gives up on an error or after [`SWITCH_TIMEOUT`].
    ///
    /// A lane prepared for a queued clip is shown from the tick on which
    /// the queue plays that clip (`item`), with whatever it has decoded by
    /// then; until then the current lane is shown.
    pub(super) fn settle_switch(&self, want: Option<i64>, item: u64) -> Settle {
        let Some(p) = self.lanes().1 else {
            return Settle::None;
        };
        if p.item != 0 {
            if p.item == item {
                return Settle::Committed(self.commit(&p));
            }
            if let Err(e) = usable(&p) {
                self.abandon(&p, e);
            }
            return Settle::None;
        }
        match switch_ready(&p, want) {
            Ok(true) => Settle::Committed(self.commit(&p)),
            Ok(false) => Settle::Waiting,
            Err(e) => {
                self.abandon(&p, e);
                Settle::None
            }
        }
    }

    /// Show lane `p` from now on, and let the old one go. Returns the number
    /// of the old lane's pictures handed to the release thread.
    fn commit(&self, p: &Arc<Lane>) -> usize {
        let old = {
            let mut lanes = lock_waits::lock(Waited::Lanes, &self.lanes);
            if !lanes.pending.as_ref().is_some_and(|q| Arc::ptr_eq(q, p)) {
                return 0;
            }
            lanes.pending = None;
            std::mem::replace(&mut lanes.current, Arc::clone(p))
        };
        // From now on it follows the cursor.
        p.fetcher.set_aim(None);
        // The old fetcher reports nowhere from now on; then the new one
        // hands what it knows to the player's stats and reports there.
        old.fetcher
            .retarget(Arc::new(PlayerStats::new(&self.block_id)), |_, _| {});
        old.halt();
        p.fetcher.retarget(Arc::clone(&self.stats), |from, to| {
            to.adopt_source(from, p.ident.clone())
        });
        info!(
            "Replay {}: now showing {} (was {})",
            self.block_id,
            p.ident.source.as_deref().unwrap_or("?"),
            old.ident.source.as_deref().unwrap_or("?")
        );
        if p.announce {
            self.timeline.source_changed(
                &self.block_id,
                p.ident.source.clone(),
                p.client_ref.clone(),
            );
        } else {
            // The source shown stays; only the stretch of it changed.
            self.stats.set_pending_source(None);
        }
        // Taken, so that it is freed outside every lock. Listed first, so
        // that its pictures are not read as spare buffers meanwhile.
        let parked = Arc::new(Mutex::new(FrameStore::default()));
        self.holding.note_waiting(&parked);
        *lock(&parked) = std::mem::take(&mut *lock_waits::lock(Waited::Decoded, &old.decoded));
        let (pictures, bytes) = {
            let store = lock(&parked);
            let bytes: u64 = store.segments.values().map(|d| d.bytes).sum();
            (store.frames.len(), bytes)
        };
        // An export is not in real time: it frees them here.
        if !self.clips.is_empty() || pictures == 0 {
            return 0;
        }
        // A playing player commits on its output tick: the release thread
        // frees them.
        let counted = Counted::new(&self.transition_bytes, bytes);
        self.hand_over(vec![Box::new(Parked {
            store: parked,
            _counted: counted,
        })]);
        pictures
    }

    /// Give up the switch to lane `p`: the old source stays.
    fn abandon(&self, p: &Arc<Lane>, error: String) {
        {
            let mut lanes = lock_waits::lock(Waited::Lanes, &self.lanes);
            if !lanes.pending.as_ref().is_some_and(|q| Arc::ptr_eq(q, p)) {
                return;
            }
            lanes.pending = None;
        }
        p.halt();
        self.stats.set_pending_source(None);
        // Before the client hears of it: the state it reads then is settled.
        self.timeline.drop_incoming(&self.stats, Some(&p.ident));
        warn!(
            "Replay {}: switch to {} given up, staying on {}: {}",
            self.block_id,
            p.ident.source.as_deref().unwrap_or("?"),
            self.stats.source_ident().source.as_deref().unwrap_or("?"),
            error
        );
        self.lane_failed(p, error);
    }

    /// Tell the client a lane will not be shown, if it is a switch it
    /// heard of.
    fn lane_failed(&self, p: &Lane, error: String) {
        if p.announce {
            self.timeline.source_failed(
                &self.block_id,
                p.ident.source.clone(),
                error,
                p.client_ref.clone(),
            );
        }
    }

    /// Prepare the queue's next clip: a lane at its in point, with the
    /// clip's source for this angle or else the source shown. Once per
    /// clip, while no other switch is under way; a prepared lane whose clip
    /// left the queue (cleared, replaced) is dropped. Called by the
    /// scheduler.
    pub(super) fn prepare_queued(&self) {
        let Some(open) = self.switching.as_ref() else {
            return;
        };
        let (playing, next) = self.timeline.queue_view();
        let (current, pending) = self.lanes();
        if let Some(p) = pending {
            let wanted = p.item == playing || next.as_ref().is_some_and(|i| i.seq == p.item);
            if p.item != 0 && !wanted {
                self.drop_pending(&p, "its clip left the queue");
            }
            return;
        }
        let Some(item) = next else {
            return;
        };
        if self.prepared.swap(item.seq, Ordering::Relaxed) == item.seq {
            return;
        }
        let (opened, announce) = match item.source_for(&self.block_id) {
            Some(s) => (
                Ok(s.clone()),
                current.uri.as_deref() != Some(s.uri.as_str()),
            ),
            None => match &current.uri {
                Some(uri) => (open(uri), false),
                None => return,
            },
        };
        let opened = match opened {
            Ok(o) => o,
            Err(e) => {
                warn!(
                    "Replay {}: the clip queued next cannot be prepared: {}",
                    self.block_id, e
                );
                return;
            }
        };
        let lane = self.new_lane(opened, item.client_ref.clone(), item.seq, announce);
        lane.fetcher.set_aim(Some(item.start));
        debug!(
            "Replay {}: preparing queued clip {} on {}",
            self.block_id,
            item.seq,
            lane.ident.source.as_deref().unwrap_or("?")
        );
        {
            let mut lanes = lock(&self.lanes);
            if lanes.pending.is_some() {
                // A switch came in meanwhile: it goes first.
                drop(lanes);
                lane.halt();
                self.prepared.store(0, Ordering::Relaxed);
                return;
            }
            lanes.pending = Some(Arc::clone(&lane));
        }
        lane.spawn();
        if announce {
            self.stats.set_pending_source(lane.ident.source.clone());
        }
        if !self.alive() {
            lane.halt();
        }
    }

    /// Offline: show the source `uri` (opened with `open`) from now on, once
    /// its lane has the picture at group time `aim`, the in point of the clip
    /// that plays from it. The same lane, decode and commit as a switch at
    /// runtime, without a client to tell. `Err(None)` when the player stops;
    /// `Err(Some(why))` when the source cannot be shown (a picture size the
    /// output refuses, no picture in time): the export fails.
    pub(super) fn open_clip_lane(
        &self,
        open: &OpenSource,
        uri: &str,
        aim: i64,
    ) -> Result<(), Option<String>> {
        let opened = open(uri).map_err(Some)?;
        let lane = self.new_lane(opened, None, 0, false);
        lane.fetcher.set_aim(Some(aim));
        lock(&self.lanes).pending = Some(Arc::clone(&lane));
        lane.spawn();
        loop {
            if !self.alive() {
                lane.halt();
                return Err(None);
            }
            let ready = match switch_ready(&lane, Some(aim)) {
                Ok(false) => short_ready(&lane, aim, self.decode_ahead_ns),
                other => other,
            };
            match ready {
                Ok(true) => {
                    self.commit(&lane);
                    return Ok(());
                }
                Ok(false) => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => {
                    self.abandon(&lane, e.clone());
                    return Err(Some(e));
                }
            }
        }
    }

    /// Offline preflight: open the source `uri` as a lane at group time
    /// `aim` (the in point of the first clip that plays from it), wait until
    /// its first segment is decoded, and report what was found; the lane is
    /// then dropped, never shown. With `audio`, the part of a clip that names
    /// audio tracks, it also counts the source's tracks there
    /// ([`Self::preflight_audio_tracks`]). `Err(None)` when the player stops;
    /// `Err(Some(why))` when the source cannot be played or gives no picture
    /// in time.
    pub(super) fn preflight_source(
        &self,
        open: &OpenSource,
        uri: &str,
        aim: i64,
        audio: Option<(i64, i64)>,
    ) -> Result<SourceFacts, Option<String>> {
        let opened = open(uri).map_err(Some)?;
        let lane = self.new_lane(opened, None, 0, false);
        lane.fetcher.set_aim(Some(aim));
        lock(&self.lanes).pending = Some(Arc::clone(&lane));
        lane.spawn();
        let result = loop {
            if !self.alive() {
                break Err(None);
            }
            // The layout is stored before a segment is refused for it, so a
            // source of another size is seen here, not as an error.
            let caps = lock(&lane.caps).clone();
            if let Some(caps) = caps {
                break Ok(caps);
            } else if let Err(e) = usable(&lane) {
                break Err(Some(e));
            }
            if lane.created.elapsed() > SWITCH_TIMEOUT {
                break Err(Some(format!(
                    "no picture from the source within {} s",
                    SWITCH_TIMEOUT.as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let result = match (result, audio) {
            (Ok(caps), Some((from, to))) => self
                .preflight_audio_tracks(&lane, from, to)
                .map(|audio_tracks| SourceFacts { caps, audio_tracks }),
            (Ok(caps), None) => Ok(SourceFacts {
                caps,
                audio_tracks: 0,
            }),
            (Err(e), _) => Err(e),
        };
        self.drop_pending(&lane, "preflight done");
        result
    }

    /// Offline preflight: the audio tracks of the source `lane` reads, counted
    /// in `[from, to)` (group time), the part of a clip that names tracks, as
    /// the first segment there with sound has them. A segment without sound
    /// says nothing about the source, so the lane is aimed on past it (#2106).
    /// When no segment of the part has sound, or the part has no media, the
    /// count is that of what the lane decoded elsewhere: 0 when nothing it
    /// decoded had sound. The lane is left aimed at the segment counted, so
    /// that an export starting there does not decode it again.
    pub(super) fn preflight_audio_tracks(
        &self,
        lane: &Arc<Lane>,
        from: i64,
        to: i64,
    ) -> Result<usize, Option<String>> {
        let offset = lane.stats().offset_ns();
        // In the source's own time.
        let mut at = from.saturating_sub(offset);
        let end = to.saturating_sub(offset);
        let mut deadline = Instant::now() + OFFLINE_FRAME_TIMEOUT;
        loop {
            if !self.alive() {
                return Err(None);
            }
            // Nothing left to look at. A source that failed (or changed to a
            // layout the output refuses) gives no more segments either.
            let done = at >= end
                || lane
                    .stats()
                    .source_extent()
                    .is_some_and(|(s, e)| at >= e || end <= s)
                || lane.error().is_some();
            if !done {
                let listed = lane.store().segments_in(at, end);
                // A segment that failed to decode is passed over, as in
                // `wait_audio`.
                let next = {
                    let failed = lock(&lane.failed);
                    listed
                        .iter()
                        .find(|s| failed.attempts(&s.start_ns) == 0)
                        .cloned()
                };
                let aim = next.as_ref().map_or(at, |s| s.start_ns.max(at));
                lane.fetcher.set_aim(Some(aim.saturating_add(offset)));
                let skip_to = match next {
                    Some(s) => match lock(&lane.decoded).audio_done.get(&s.start_ns) {
                        Some(0) => Some(s.end_ns),
                        Some(found) => return Ok(*found),
                        None => None,
                    },
                    // Only failed segments, or a hole of the recording.
                    None => match listed.last() {
                        Some(s) => Some(s.end_ns),
                        None => lane
                            .store()
                            .hold()
                            .filter(|h| h.holds(at))
                            .map(|h| h.hole.1),
                    },
                };
                if let Some(t) = skip_to {
                    at = t;
                    deadline = Instant::now() + OFFLINE_FRAME_TIMEOUT;
                    continue;
                }
            }
            let known = lock(&lane.stats().audio_track_labels).len();
            let any_decoded = known > 0 || !lock(&lane.decoded).audio_done.is_empty();
            let late = Instant::now() > deadline;
            if any_decoded && (done || late) {
                return Ok(known);
            }
            if late {
                return Err(Some(format!(
                    "no audio from the source after {:?}",
                    OFFLINE_FRAME_TIMEOUT
                )));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Drop the pending lane `p` without showing it.
    fn drop_pending(&self, p: &Arc<Lane>, why: &str) {
        {
            let mut lanes = lock_waits::lock(Waited::Lanes, &self.lanes);
            if !lanes.pending.as_ref().is_some_and(|q| Arc::ptr_eq(q, p)) {
                return;
            }
            lanes.pending = None;
        }
        p.halt();
        if p.announce {
            self.stats.set_pending_source(None);
        }
        self.timeline.drop_incoming(&self.stats, Some(&p.ident));
        debug!("Replay {}: prepared lane dropped: {}", self.block_id, why);
        self.lane_failed(p, why.to_string());
    }

    /// A lane for `source`, not started, reading into stats of its own (so
    /// the group sees the shown source's extent, grid and index until it is
    /// shown). The trim is the new source's (else the player's own).
    pub(super) fn new_lane(
        &self,
        source: OpenedSource,
        client_ref: Option<String>,
        item: u64,
        announce: bool,
    ) -> Arc<Lane> {
        let OpenedSource {
            index, uri, ident, ..
        } = source;
        let stats = Arc::new(PlayerStats::with_config(
            &self.block_id,
            PlayerConfig {
                source: ident.source.clone(),
                source_id: ident.source_id.clone(),
                store: ident.store.clone(),
                offset_ns: self.stats.config.offset_ns,
                flow_id: self.stats.config.flow_id,
                ..Default::default()
            },
        ));
        let fetcher = Fetcher::new(
            &self.block_id,
            index,
            Arc::clone(&self.timeline),
            stats,
            self.prefetch_s,
        );
        let lane = Lane::new(fetcher, Some(uri), ident, client_ref, item, announce);
        self.note_lane(&lane);
        lane
    }
}

/// Whether lane `p` can be shown at all: an error says why not (see
/// [`switch_ready`]).
fn usable(p: &Lane) -> Result<(), String> {
    if let Some(e) = p.error() {
        return Err(e);
    }
    if p.store().info().is_some_and(|i| !i.absolute_time) {
        return Err("the source is not on real TAI (no common time with the group)".into());
    }
    Ok(())
}

/// Whether lane `p`, being switched to, can be shown at group time `want`:
/// it has the frame for it (or the frame a hole holds), or its media does
/// not reach there (nothing to wait for). An error gives the switch up: the
/// source cannot be played or decoded into the output's layout, it is not
/// on real TAI (it would not line up with the group), or no picture came
/// within [`SWITCH_TIMEOUT`].
fn switch_ready(p: &Lane, want: Option<i64>) -> Result<bool, String> {
    usable(p)?;
    if p.created.elapsed() > SWITCH_TIMEOUT {
        return Err(format!(
            "no picture from the source within {} s",
            SWITCH_TIMEOUT.as_secs()
        ));
    }
    let stats = p.stats();
    let (Some(want), Some(grid), Some((start, end))) = (want, stats.grid(), stats.source_extent())
    else {
        return Ok(false);
    };
    let t = want.saturating_sub(stats.offset_ns());
    if t < start || t >= end {
        return Ok(true);
    }
    let decoded = lock(&p.decoded);
    if frame_holding(&decoded.frames, t, grid.frame_ns().ceil() as i64).is_some() {
        return Ok(true);
    }
    Ok(p.store()
        .hold()
        .filter(|h| h.holds(t))
        .is_some_and(|h| held_in(&decoded, &h.seg).is_some()))
}

/// Offline only, when [`switch_ready`] says no: whether lane `p` has decoded
/// what covers `want`, got fewer frames than the timerange holds, and has the
/// picture the offline tick shows instead (see [`held_in_short`], as
/// `wait_frame` uses it on a clip's first tick). An error when every segment
/// listed is decoded and there is no picture to show.
fn short_ready(p: &Lane, want: i64, ahead_ns: i64) -> Result<bool, String> {
    let stats = p.stats();
    let Some(grid) = stats.grid() else {
        return Ok(false);
    };
    let t = want.saturating_sub(stats.offset_ns());
    let listed = p.store().segments_in(t, t.saturating_add(ahead_ns));
    let floor = t.saturating_sub(grid.frame_ns().ceil() as i64);
    let decoded = lock(&p.decoded);
    match held_in_short(&decoded, &listed, t, floor, None) {
        Some(ShortPick::Show(..)) => Ok(true),
        Some(ShortPick::NoPicture(segment)) => Err(no_picture_to_show(segment, t)),
        None => Ok(false),
    }
}

impl SourceControl for ReplayPlayer {
    fn open_source(&self, uri: &str) -> Result<OpenedSource, String> {
        let open = self
            .switching
            .as_ref()
            .ok_or("this player cannot switch source")?;
        open(uri)
    }

    fn begin_switch(&self, source: OpenedSource, client_ref: Option<String>) {
        let OpenedSource {
            index,
            uri,
            ident,
            media,
        } = source;
        if !self.alive() || !self.started.load(Ordering::SeqCst) {
            self.timeline.drop_incoming(&self.stats, None);
            self.timeline.source_failed(
                &self.block_id,
                ident.source,
                "the player is not running".into(),
                client_ref,
            );
            return;
        }
        let (current, pending) = self.lanes();
        if pending.is_none() && current.uri.as_deref() == Some(uri.as_str()) {
            // Already shown: nothing to switch.
            self.stats.set_incoming(None);
            self.timeline
                .source_changed(&self.block_id, ident.source, client_ref);
            return;
        }
        let source = OpenedSource {
            index,
            uri,
            ident: ident.clone(),
            media,
        };
        let lane = self.new_lane(source, client_ref, 0, true);
        info!(
            "Replay {}: switching from {} to {}",
            self.block_id,
            current.ident.source.as_deref().unwrap_or("?"),
            lane.ident.source.as_deref().unwrap_or("?")
        );
        lane.spawn();
        let replaced = lock(&self.lanes).pending.replace(Arc::clone(&lane));
        self.stats.set_pending_source(lane.ident.source.clone());
        // The latest switch says which media is on its way.
        match media {
            SourceMedia::Range(from, to) => self.stats.set_incoming(Some((ident, (from, to)))),
            _ => self.timeline.drop_incoming(&self.stats, None),
        }
        if let Some(old) = replaced {
            old.halt();
            if old.item != 0 {
                // A queued clip's lane: prepare that clip again once this
                // switch has settled.
                let _ = self.prepared.compare_exchange(
                    old.item,
                    0,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                );
            }
            self.lane_failed(&old, "replaced by a later switch".into());
        }
        // Shut down meanwhile: the shutdown may not have seen the new lane.
        if !self.alive() {
            lane.halt();
        }
    }

    fn pending_stats(&self) -> Option<Arc<PlayerStats>> {
        lock(&self.lanes).pending.as_ref().map(|p| p.stats())
    }
}
