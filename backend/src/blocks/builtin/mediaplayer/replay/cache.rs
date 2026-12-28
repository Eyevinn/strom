//! Index window and coded-bytes cache of one replay player.
//!
//! A fetcher thread with its own small async runtime keeps, around the
//! group cursor:
//! - the index: segments listed from the [`SourceIndex`] in fixed TAI chunks,
//!   plus, when the source can grow, a live poll at segment cadence of the
//!   newest segments back to the edge the index knows (a newest-first page,
//!   no time filter), and now and then a bounded listing of a hole just
//!   behind the edge, for segments registered late; these requests run as
//!   tasks of their own, off the fetch loop. A listed chunk near the cursor
//!   that still has a hole is listed again with backoff, so media registered
//!   long after (or a stretch a poll that fell behind skipped) is found;
//! - the coded bytes of the segments within `[T - behind, T + ahead]`, fetched
//!   nearest first in the direction of travel, a few at a time.
//!
//! The decode side only reads this store, so the output tick never waits on
//! the network: a segment whose bytes have not arrived is simply not decoded
//! yet, and the tick repeats its last frame.

use super::backoff::{worth_warning, Backoff};
use super::decode::check_supported;
use super::source::{is_gone, Segment, Since, SourceIndex, SourceInfo};
use super::timeline::{IndexView, PlayerStats, ReplayTimeline, TimeDomain, TimeSource};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tracing::{debug, info, warn};

const S: i64 = 1_000_000_000;
/// Index listing granularity on the TAI timeline.
const CHUNK_NS: i64 = 20 * S;
/// Listed chunks kept either side of the cursor's chunk.
const KEEP_CHUNKS: i64 = 15;
/// Concurrent object fetches per player.
const MAX_INFLIGHT: usize = 4;
/// Wait before listing a failed chunk again: doubling up to the max.
const LIST_RETRY: Duration = Duration::from_millis(250);
const LIST_RETRY_MAX: Duration = Duration::from_secs(5);
/// Wait before fetching a failed segment again: doubling up to the max.
const FETCH_RETRY: Duration = Duration::from_millis(500);
const FETCH_RETRY_MAX: Duration = Duration::from_secs(30);
/// A failed fetch re-lists its chunk (URLs may have expired), but not more
/// often than this.
const RELIST_MIN: Duration = Duration::from_secs(5);
/// Default budget for one player's coded bytes. `STROM_REPLAY_CODED_MB`
/// overrides it. The window ahead can be up to two minutes (`read_ahead_s`),
/// over 1 GB at 50 Mbit/s with the window behind. Per player, not shared:
/// with the decoded budget (`player.rs`) a player can hold about 1.25 GB, so
/// a group of 8 angles about 10 GB.
const DEFAULT_CODED_BUDGET_MB: u64 = 512;
/// Segments kept fetched whatever the budget: the most urgent ones.
const MIN_CODED_SEGMENTS: usize = 2;
/// How often a source that grows is asked for its first segment: where its
/// start is, which moves when the store deletes old media (retention). A
/// fetch that finds a segment gone asks at once.
const FIRST_POLL: Duration = Duration::from_secs(10);
/// Wait between two lookups of the start caused by gone segments.
const FIRST_POLL_MIN: Duration = Duration::from_secs(1);
/// Wait before polling the live edge again after a failed poll: the segment
/// cadence doubling per consecutive failure, up to this.
const LIVE_POLL_RETRY_MAX: Duration = Duration::from_secs(5);

/// How long the gateway may hold a live poll (`wait_ms`) until a segment is
/// registered, unless `STROM_REPLAY_LONG_POLL_MS` says otherwise (0: never
/// hold, poll at segment cadence).
const LONG_POLL_DEFAULT_MS: u32 = 3000;
/// The least time between the starts of two live polls when they are held:
/// a gateway that ignores the parameters answers at once.
const LONG_POLL_FLOOR: Duration = Duration::from_millis(100);
/// A held poll that comes back without news in less than this share of the
/// wait asked for (a quarter) was not held: the gateway does not know the
/// long-poll parameters. A share, not a fixed time, because a plain listing
/// takes 60-120 ms on a real gateway.
const LONG_POLL_IMMEDIATE_SHARE: u32 = 4;
/// A poll with no news that comes back before this share of the wait (nine
/// tenths) is "early"; this many early answers in a row also mean a gateway
/// that does not hold (it may cap the hold below what we ask, or answer a
/// bit slower than the share above).
const LONG_POLL_EARLY_NUM: u32 = 9;
const LONG_POLL_EARLY_DEN: u32 = 10;
const LONG_POLL_EARLY_STREAK: u32 = 3;
/// After that, how long the live poll keeps to segment cadence before it
/// tries the long form again (the gateway may have been upgraded).
const LONG_POLL_RETRY: Duration = Duration::from_secs(300);

/// Failures in a row of a poll that asked to wait, after which the polls stay
/// plain (a gateway that answers the extra query parameters with an error).
const LONG_POLL_FAILURE_STREAK: u32 = 3;

/// `wait_ms` of the live poll from the environment.
fn long_poll_ms() -> u32 {
    strom_types::env::var_opt("STROM_REPLAY_LONG_POLL_MS")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(LONG_POLL_DEFAULT_MS)
}

/// Whether the live poll asks the gateway to hold it, and the memory of a
/// gateway that does not.
#[derive(Debug)]
struct LongPoll {
    wait_ms: u32,
    /// Poll plainly (at segment cadence) until then.
    plain_until: Option<Instant>,
    /// Answers in a row with nothing new that came back before the wait.
    early: u32,
}

impl LongPoll {
    fn new(wait_ms: u32) -> Self {
        Self {
            wait_ms,
            plain_until: None,
            early: 0,
        }
    }

    /// The `wait_ms` for a poll started at `now`; 0 for a plain one.
    fn wait_ms(&self, now: Instant) -> u32 {
        match self.plain_until {
            Some(t) if now < t => 0,
            _ => self.wait_ms,
        }
    }

    /// A poll that asked to wait failed `failures` times in a row: a gateway
    /// that refuses the extra query parameters never answers early, so the
    /// early-answer check cannot see it. Poll plainly for a while. True when it
    /// switched.
    fn failed(&mut self, asked_ms: u32, failures: u32, now: Instant) -> bool {
        if asked_ms == 0 || failures < LONG_POLL_FAILURE_STREAK {
            return false;
        }
        self.early = 0;
        self.plain_until = Some(now + LONG_POLL_RETRY);
        true
    }

    /// A poll asked to wait `asked_ms` and answered after `took`, with or
    /// without a segment past the edge. True when that shows a gateway that
    /// does not hold: the polls stay plain for a while.
    fn answered(&mut self, asked_ms: u32, took: Duration, news: bool, now: Instant) -> bool {
        if asked_ms == 0 || news {
            self.early = 0;
            return false;
        }
        let asked = Duration::from_millis(u64::from(asked_ms));
        if took >= asked * LONG_POLL_EARLY_NUM / LONG_POLL_EARLY_DEN {
            // Held for (nearly) the whole wait: the gateway holds.
            self.early = 0;
            return false;
        }
        self.early += 1;
        if took < asked / LONG_POLL_IMMEDIATE_SHARE || self.early >= LONG_POLL_EARLY_STREAK {
            self.early = 0;
            self.plain_until = Some(now + LONG_POLL_RETRY);
            return true;
        }
        false
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A fetched segment: its end (TAI ns) and its bytes.
type Fetched = (i64, Arc<Vec<u8>>);

/// Segments known around the cursor and the bytes fetched for them. Keyed by
/// segment start (TAI ns), which stays stable as a live index grows.
#[derive(Default)]
pub struct SegmentStore {
    index: Mutex<BTreeMap<i64, Arc<Segment>>>,
    /// Fetched bytes by segment start, with the segment's end (eviction keeps
    /// a segment that overlaps the window, however long it is).
    bytes: Mutex<HashMap<i64, Fetched>>,
    info: Mutex<Option<SourceInfo>>,
    hold: Mutex<Option<Hold>>,
}

/// The cursor is in a hole of the recording: the picture to hold is the last
/// frame of `seg`, the segment that ends where the hole starts. `hole` is
/// `[start, end)`, its end the media after it, or as far as the index has
/// listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub seg: Arc<Segment>,
    pub hole: (i64, i64),
}

impl Hold {
    pub fn holds(&self, t: i64) -> bool {
        self.hole.0 <= t && t < self.hole.1
    }
}

impl SegmentStore {
    /// The hole the cursor is in, if any, and what to show there.
    pub fn hold(&self) -> Option<Hold> {
        lock(&self.hold).clone()
    }

    pub fn info(&self) -> Option<SourceInfo> {
        lock(&self.info).clone()
    }

    /// Segments overlapping `[start, end)`.
    pub fn segments_in(&self, start: i64, end: i64) -> Vec<Arc<Segment>> {
        let index = lock(&self.index);
        let mut out = Vec::new();
        // The segment containing `start` begins before it.
        if let Some((_, s)) = index.range(..start).next_back() {
            if s.end_ns > start {
                out.push(Arc::clone(s));
            }
        }
        out.extend(index.range(start..end).map(|(_, s)| Arc::clone(s)));
        out
    }

    pub fn bytes(&self, start: i64) -> Option<Arc<Vec<u8>>> {
        lock(&self.bytes).get(&start).map(|(_, b)| Arc::clone(b))
    }

    fn insert(&self, segs: impl IntoIterator<Item = Segment>) {
        let mut index = lock(&self.index);
        for s in segs {
            index.insert(s.start_ns, Arc::new(s));
        }
    }

    /// Insert the segments the index does not have yet (by start), keeping
    /// those it has: a live poll lists the same few again.
    fn insert_new(&self, segs: impl IntoIterator<Item = Segment>) {
        let mut index = lock(&self.index);
        for s in segs {
            index.entry(s.start_ns).or_insert_with(|| Arc::new(s));
        }
    }
}

/// A hole shorter than this between two segments is rounding, not a gap,
/// when the frame rate is not known (else see [`seam_tolerance`]).
const MIN_GAP_NS: i64 = 1_000_000;
/// How often a player recomputes what it publishes about its index.
const INDEX_VIEW_EVERY: Duration = Duration::from_millis(500);
/// A hole younger than this behind the live edge may still fill with a
/// segment registered late: it is not reported as a gap yet.
const LIVE_BACKFILL_NS: i64 = 10 * S;
/// How far behind the live edge a hole is listed again for segments
/// registered late (an uploader that parked them during an outage). A hole
/// older than this fills when the cursor comes near it: a listed chunk with
/// a hole is listed again (see [`CHUNK_RELIST`]).
const LATE_BACKFILL_NS: i64 = 60 * S;
/// Wait between listings of the same hole behind the live edge: doubling
/// from the first to the max. The newest-first page of each poll covers the
/// last few segments anyway, so this is for older holes only.
const HOLE_RETRY: Duration = Duration::from_secs(1);
const HOLE_RETRY_MAX: Duration = Duration::from_secs(10);
/// Wait before a listed chunk near the cursor that has a hole (media
/// registered late, or a stretch a live poll skipped) is listed again, from
/// its last listing: doubling per listing that leaves the hole, up to the
/// max. Only for a source that grows; one bounded listing by time each.
const CHUNK_RELIST: Duration = Duration::from_secs(1);
const CHUNK_RELIST_MAX: Duration = Duration::from_secs(30);
/// Weight of the coded bytes already seen in the bitrate estimate, per
/// second of media fetched since: the estimate follows the bitrate over tens
/// of seconds, not the size of the last segment.
const BITRATE_DECAY_PER_S: f64 = 0.95;
/// Coverage intervals kept before the far ones are forgotten.
const MAX_COVERAGE_INTERVALS: usize = 2048;
/// What a pruning keeps around the cursor and the live edge.
const COVERAGE_KEEP_NS: i64 = 900 * S;
/// Segments per page of a live poll, newest first: some seconds of
/// segments, so a segment registered a little late (after a later one) is in
/// the next poll's page without a listing of its own.
const LIVE_POLL_PAGE: usize = 8;
/// Pages one live poll reads at most. When the source has more new segments
/// (the index fell behind), the stretch between is a hole: listed by time if
/// it is within [`LATE_BACKFILL_NS`] of the edge, else by chunk when the
/// cursor gets there.
const LIVE_POLL_PAGES: usize = 4;
/// How far from the cursor's window an open hole is followed: chunks are
/// listed outwards from it until media closes it, up to this far.
const RESOLVE_REACH_NS: i64 = 600 * S;

/// The longest hole between two segments that is a seam, not a gap: just
/// under one frame period (timestamp rounding, writer jitter), so that a
/// single missing frame still counts as a gap.
pub fn seam_tolerance(frame_ns: Option<f64>) -> i64 {
    frame_ns.map_or(MIN_GAP_NS, |f| (f as i64 - MIN_GAP_NS).max(MIN_GAP_NS))
}

/// Insert `[s, e)` into sorted, disjoint intervals, merging those that
/// overlap or are at most `tol` apart.
fn insert_interval(v: &mut Vec<(i64, i64)>, s: i64, e: i64, tol: i64) {
    if e <= s {
        return;
    }
    let (mut ns, mut ne) = (s, e);
    let mut out = Vec::with_capacity(v.len() + 1);
    let mut placed = false;
    for &(a, b) in v.iter() {
        if b.saturating_add(tol) < ns {
            out.push((a, b));
        } else if a > ne.saturating_add(tol) {
            if !placed {
                out.push((ns, ne));
                placed = true;
            }
            out.push((a, b));
        } else {
            ns = ns.min(a);
            ne = ne.max(b);
        }
    }
    if !placed {
        out.push((ns, ne));
    }
    *v = out;
}

/// What a player's index has learned about its source, kept for the
/// player's life: the stretches it has listed, and the stretches media
/// covers. A few intervals, not the segments, so it survives the eviction of
/// the index around the cursor; a hole is known once it has been listed from
/// the media before it to the media after it, however many listings that
/// took.
#[derive(Debug, Default)]
pub struct Coverage {
    /// Listed stretches, merged where they touch.
    listed: Vec<(i64, i64)>,
    /// Media, merged across seams of up to the tolerance.
    media: Vec<(i64, i64)>,
}

/// The hole a point is in: where the media before it ends and the media
/// after it starts, each `None` while the index has not listed that far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoleAt {
    pub start: Option<i64>,
    pub end: Option<i64>,
    /// The listed stretch around the point.
    pub listed: (i64, i64),
}

impl Coverage {
    pub fn add_listed(&mut self, s: i64, e: i64) {
        insert_interval(&mut self.listed, s, e, 0);
    }

    pub fn add_media(&mut self, s: i64, e: i64, tol: i64) {
        insert_interval(&mut self.media, s, e, tol);
    }

    /// Intervals held, listed and media.
    pub fn intervals(&self) -> usize {
        self.listed.len() + self.media.len()
    }

    /// Forget all outside `keep`: listed and media are both cut to it, so a
    /// hole is never reported where media was forgotten but its listing
    /// kept.
    pub fn retain_within(&mut self, keep: &[(i64, i64)]) {
        let mut k = Vec::new();
        for &(s, e) in keep {
            insert_interval(&mut k, s, e, 0);
        }
        let cut = |v: &[(i64, i64)]| -> Vec<(i64, i64)> {
            v.iter()
                .flat_map(|&(s, e)| {
                    k.iter().filter_map(move |&(ks, ke)| {
                        let (a, b) = (s.max(ks), e.min(ke));
                        (b > a).then_some((a, b))
                    })
                })
                .collect()
        };
        self.listed = cut(&self.listed);
        self.media = cut(&self.media);
    }

    /// Holes between two pieces of media that overlap `[lo, hi)`, whole
    /// (not clipped), oldest first.
    pub fn gaps_in(&self, lo: i64, hi: i64) -> Vec<(i64, i64)> {
        self.media
            .windows(2)
            .map(|w| (w[0].1, w[1].0))
            .filter(|&(a, b)| b > lo && a < hi)
            .collect()
    }

    /// Whether media leaves any of `[a, b)` uncovered (seams within the
    /// tolerance count as covered). An empty stretch has no hole.
    pub fn has_hole(&self, a: i64, b: i64) -> bool {
        b > a && !self.media.iter().any(|&(s, e)| s <= a && b <= e)
    }

    /// The listed stretch that holds `[a, b]`.
    fn listed_around(&self, a: i64, b: i64) -> Option<(i64, i64)> {
        self.listed.iter().copied().find(|&(s, e)| s <= a && b <= e)
    }

    /// Holes in the source: stretches of at least `tol` between two pieces
    /// of media that the index has listed from end to end, within `extent`.
    pub fn view(&self, extent: (i64, i64), tol: i64) -> IndexView {
        let clip = |(s, e): (i64, i64)| {
            let (s, e) = (s.max(extent.0), e.min(extent.1));
            (e > s).then_some((s, e))
        };
        let gaps = self
            .media
            .windows(2)
            .map(|w| (w[0].1, w[1].0))
            .filter(|&(a, b)| b - a >= tol && self.listed_around(a, b).is_some())
            .filter_map(clip)
            .collect();
        IndexView {
            listed: self.listed.iter().copied().filter_map(clip).collect(),
            gaps,
        }
    }

    /// The hole `t` is in, if the index has listed `t` and no media covers
    /// it. Outside `extent` (before the first or after the last segment) is
    /// not a hole.
    pub fn hole_at(&self, t: i64, extent: (i64, i64)) -> Option<HoleAt> {
        if t < extent.0 || t >= extent.1 || self.media.iter().any(|&(s, e)| s <= t && t < e) {
            return None;
        }
        let listed = self.listed_around(t, t)?;
        let before = self.media.iter().rev().find(|m| m.1 <= t).map(|m| m.1);
        let after = self.media.iter().find(|m| m.0 > t).map(|m| m.0);
        Some(HoleAt {
            start: before.filter(|&a| listed.0 <= a),
            end: after.filter(|&b| b <= listed.1),
            listed,
        })
    }

    /// A point to list next, to close a hole whose end the index has not
    /// reached: an edge of a listed stretch, inside `extent`, that no media
    /// crosses, within [`RESOLVE_REACH_NS`] of `[lo, hi]`. The nearest to
    /// `cursor` first.
    pub fn to_resolve(&self, cursor: i64, lo: i64, hi: i64, extent: (i64, i64)) -> Option<i64> {
        // Media at an edge (touching it counts: a listing does not return
        // the segment that ends where it starts) means the stretch beyond
        // it is not a hole the index is inside of.
        let at_start = |p: i64| self.media.iter().any(|&(s, e)| s <= p && p < e);
        let at_end = |p: i64| self.media.iter().any(|&(s, e)| s < p && p <= e);
        let near = |p: i64| p >= lo - RESOLVE_REACH_NS && p <= hi + RESOLVE_REACH_NS;
        let mut edges = Vec::new();
        for &(ls, le) in &self.listed {
            // Open on the left: list what is before `ls`.
            if ls > extent.0 && near(ls) && !at_start(ls) {
                edges.push(ls - 1);
            }
            if le < extent.1 && near(le) && !at_end(le) {
                edges.push(le);
            }
        }
        edges.into_iter().min_by_key(|p| (p - cursor).abs())
    }
}

/// Segments ordered by urgency: from the cursor outwards, with distance
/// against the direction of travel counting double.
pub fn by_urgency(segs: &[Arc<Segment>], cursor: i64, forward: bool) -> Vec<Arc<Segment>> {
    let mut v: Vec<Arc<Segment>> = segs.to_vec();
    v.sort_by_key(|s| {
        let contains = s.start_ns <= cursor && cursor < s.end_ns;
        let ahead = if forward {
            s.start_ns >= cursor
        } else {
            s.end_ns <= cursor
        };
        let dist = if contains {
            0
        } else if s.start_ns > cursor {
            s.start_ns - cursor
        } else {
            cursor - s.end_ns
        };
        // Ahead weighs half as much as behind.
        (if contains || ahead { dist } else { dist * 2 }, s.start_ns)
    });
    v
}

/// The most urgent of `order` (ordered by urgency) whose bytes (coded here,
/// decoded in the player) fit in `budget`, counting `size_of` each. The
/// first `min_keep` always fit. Stops at the first that does not, so what is
/// kept is never less urgent than what is left out.
pub(super) fn within_budget(
    order: &[Arc<Segment>],
    size_of: impl Fn(&Segment) -> u64,
    budget: u64,
    min_keep: usize,
) -> Vec<Arc<Segment>> {
    let mut total = 0u64;
    let mut out = Vec::new();
    for (i, s) in order.iter().enumerate() {
        total = total.saturating_add(size_of(s));
        if i >= min_keep && total > budget {
            break;
        }
        out.push(Arc::clone(s));
    }
    out
}

/// Which index chunks have been listed. A chunk at the live edge gets new
/// segments from the live poll; it is listed again (dirty) when a fetch
/// failed (expired URLs), and, for a source that grows, while it has a hole
/// (see [`ChunkState::relist_due`]).
#[derive(Default)]
struct ChunkState {
    listed: HashSet<i64>,
    dirty: HashSet<i64>,
    /// When each chunk was last listed successfully.
    listed_at: HashMap<i64, Instant>,
    /// Listings in a row that left a hole in the chunk.
    holed: HashMap<i64, u32>,
}

impl ChunkState {
    /// Whether listed chunk `c`, which has a hole, is due to be listed again:
    /// [`CHUNK_RELIST`] after its last listing, doubling per listing that
    /// left the hole.
    fn relist_due(&self, c: i64, now: Instant) -> bool {
        let n = self.holed.get(&c).copied().unwrap_or(0);
        let wait = CHUNK_RELIST
            .saturating_mul(1 << n.saturating_sub(1).min(16))
            .min(CHUNK_RELIST_MAX);
        self.listed_at
            .get(&c)
            .is_none_or(|t| now.duration_since(*t) >= wait)
    }

    /// Note whether the listing of `c` just done left a hole in it.
    fn note_hole(&mut self, c: i64, hole: bool) {
        if hole {
            *self.holed.entry(c).or_insert(0) += 1;
        } else {
            self.holed.remove(&c);
        }
    }

    /// List `c` again after a failed fetch, unless it was listed recently.
    fn relist_after_fetch_error(&mut self, c: i64, now: Instant) {
        if self
            .listed_at
            .get(&c)
            .is_none_or(|t| now.duration_since(*t) >= RELIST_MIN)
        {
            self.dirty.insert(c);
        }
    }
}

/// Wait after the `failures`-th consecutive failed live poll.
fn live_poll_retry(seg_ns: i64, failures: u32) -> Duration {
    Duration::from_nanos(seg_ns.max(0) as u64)
        .saturating_mul(1 << failures.min(16))
        .min(LIVE_POLL_RETRY_MAX)
}

/// A hole behind the live edge `end` to list by time after a live poll
/// whose page knew the source from `page_from`: the newest hole older than
/// the page and within [`LATE_BACKFILL_NS`] of the edge whose backoff
/// allows. Its key (its start) and the stretch to list, bounded to it.
fn late_hole(
    end: i64,
    page_from: i64,
    coverage: &Coverage,
    holes: &mut Backoff<i64>,
) -> Option<(i64, i64, i64)> {
    let floor = end - LATE_BACKFILL_NS;
    let gaps = coverage.gaps_in(floor, page_from);
    holes.retain(|a| gaps.iter().any(|g| g.0 == *a));
    let now = Instant::now();
    let &(key, b) = gaps.iter().rev().find(|g| holes.ready(&g.0, now))?;
    Some((key, key.max(floor), b.min(page_from)))
}

/// The interval count above which coverage is pruned next, after a pruning
/// left `kept`.
fn next_prune(kept: usize) -> usize {
    MAX_COVERAGE_INTERVALS.max(kept.saturating_add(MAX_COVERAGE_INTERVALS / 2))
}

/// Coded bytes per second of media over the recent fetches, each weighted
/// by its duration and fading with [`BITRATE_DECAY_PER_S`].
#[derive(Default)]
struct Bitrate {
    bytes: f64,
    secs: f64,
}

impl Bitrate {
    fn add(&mut self, bytes: usize, duration_ns: i64) {
        if duration_ns <= 0 {
            return;
        }
        let secs = duration_ns as f64 / 1e9;
        let keep = BITRATE_DECAY_PER_S.powf(secs);
        self.bytes = self.bytes * keep + bytes as f64;
        self.secs = self.secs * keep + secs;
    }

    fn bytes_per_s(&self) -> f64 {
        if self.secs > 0.0 {
            self.bytes / self.secs
        } else {
            0.0
        }
    }
}

/// A request of the fetcher's that runs as a task of its own, at most one at
/// a time per kind. Aborted when dropped.
struct Job<T>(Option<JoinHandle<T>>);

impl<T> Default for Job<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: Send + 'static> Job<T> {
    fn is_idle(&self) -> bool {
        self.0.is_none()
    }

    fn spawn(&mut self, f: impl std::future::Future<Output = T> + Send + 'static) {
        self.0 = Some(tokio::spawn(f));
    }

    /// The result, once the task has finished (then the job is idle again).
    async fn finished(&mut self) -> Option<Result<T, JoinError>> {
        if self.0.as_ref().is_some_and(|h| h.is_finished()) {
            Some(self.0.take()?.await)
        } else {
            None
        }
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        if let Some(h) = &self.0 {
            h.abort();
        }
    }
}

fn chunk_of(tai: i64) -> i64 {
    tai.div_euclid(CHUNK_NS)
}

pub struct Fetcher {
    pub store: Arc<SegmentStore>,
    source: Arc<dyn SourceIndex>,
    timeline: Arc<ReplayTimeline>,
    /// Where what the fetcher learns about its source goes: the player's
    /// stats, or, for a source being switched to, stats of its own until
    /// the switch (see [`Fetcher::retarget`]). What the group reads (extent,
    /// grid, time domain, index) is written under this lock.
    stats: Mutex<Arc<PlayerStats>>,
    /// Why the source cannot be played (unsupported container or codec);
    /// the fetcher has stopped.
    error: Mutex<Option<String>>,
    block_id: String,
    ahead_ns: i64,
    behind_ns: i64,
    /// Most coded bytes to hold.
    coded_budget: u64,
    /// How often the start of a growing source is looked up.
    first_every: Duration,
    /// `wait_ms` of the live poll: how long a gateway may hold it (0: not).
    long_poll_ms: u32,
    /// Fetch around this group time instead of the cursor, as if play went
    /// forward from it: a clip queued to play next, prepared while the
    /// current one plays.
    aim: Mutex<Option<i64>>,
}

impl Fetcher {
    pub fn new(
        block_id: &str,
        source: Arc<dyn SourceIndex>,
        timeline: Arc<ReplayTimeline>,
        stats: Arc<PlayerStats>,
        prefetch_s: u64,
    ) -> Self {
        let ahead_ns = prefetch_s.max(2) as i64 * S;
        Self {
            store: Arc::new(SegmentStore::default()),
            source,
            timeline,
            stats: Mutex::new(stats),
            error: Mutex::new(None),
            block_id: block_id.to_string(),
            ahead_ns,
            behind_ns: (ahead_ns / 2).max(2 * S),
            coded_budget: strom_types::env::var_opt("STROM_REPLAY_CODED_MB")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|mb| *mb > 0)
                .unwrap_or(DEFAULT_CODED_BUDGET_MB)
                .saturating_mul(1 << 20),
            first_every: FIRST_POLL,
            long_poll_ms: long_poll_ms(),
            aim: Mutex::new(None),
        }
    }

    /// The stats the fetcher reports to now.
    pub fn stats(&self) -> Arc<PlayerStats> {
        Arc::clone(&lock(&self.stats))
    }

    /// Report to `to` from now on. `adopt(from, to)` runs first, under the
    /// same lock as every write the group reads: nothing the fetcher learns
    /// lands between the two, or on the old stats after.
    pub fn retarget(&self, to: Arc<PlayerStats>, adopt: impl FnOnce(&PlayerStats, &PlayerStats)) {
        let mut s = lock(&self.stats);
        adopt(&s, &to);
        *s = to;
    }

    /// Fetch around group time `t` (forward) instead of the cursor; `None`
    /// follows the cursor again.
    pub fn set_aim(&self, t: Option<i64>) {
        *lock(&self.aim) = t;
    }

    /// The group time fetched around instead of the cursor, if any.
    pub fn aim(&self) -> Option<i64> {
        *lock(&self.aim)
    }

    /// Why the source cannot be played, once the fetcher has found out.
    pub fn error(&self) -> Option<String> {
        lock(&self.error).clone()
    }

    /// Run on a dedicated thread until `stop` is set.
    pub fn spawn(self: Arc<Self>, stop: Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
        let name = format!("replay-fetch-{}", self.block_id);
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    warn!("Replay {}: no fetch runtime: {}", self.block_id, e);
                    return;
                }
            };
            // Leave at once on stop, also from a request that is waiting on
            // the network (dropping the future cancels it).
            let watch = Arc::clone(&stop);
            rt.block_on(async move {
                tokio::select! {
                    _ = self.run(stop) => {}
                    _ = async {
                        while !watch.load(Ordering::Relaxed) {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    } => {}
                }
            });
        });
        match spawned {
            Ok(h) => Some(h),
            Err(e) => {
                warn!("Replay: cannot start fetch thread: {}", e);
                None
            }
        }
    }

    async fn init(&self, stop: &AtomicBool) -> Option<(Segment, Segment)> {
        let mut backoff = Duration::from_millis(250);
        while !stop.load(Ordering::Relaxed) {
            let r = async {
                let info = self.source.info().await?;
                let first = self.source.first().await?;
                let last = self.source.last().await?;
                anyhow::Ok((info, first, last))
            }
            .await;
            // A source replay cannot decode is one clear error, not a decode
            // failure per segment and a picture that never comes.
            if let Ok((info, _, _)) = &r {
                if let Err(e) = check_supported(info.container.as_deref(), info.codec.as_deref()) {
                    *lock(&self.error) = Some(e.clone());
                    warn!(
                        "Replay {}: {} cannot be played: {}; nothing is fetched or shown",
                        self.block_id,
                        self.source.describe(),
                        e
                    );
                    return None;
                }
            }
            match r {
                Ok((info, Some(first), Some(last))) => {
                    info!(
                        "Replay {}: {} frame rate {:?}, container {:?}, codec {:?}",
                        self.block_id,
                        self.source.describe(),
                        info.frame_rate,
                        info.container,
                        info.codec
                    );
                    {
                        let stats = lock(&self.stats);
                        if let Some((n, d)) = info.frame_rate {
                            stats.init_grid(n, d, first.start_ns);
                        }
                        stats.set_time_domain(if info.absolute_time {
                            TimeDomain::Tai
                        } else {
                            TimeDomain::Unanchored
                        });
                    }
                    *lock(&self.store.info) = Some(info);
                    return Some((first, last));
                }
                Ok(_) => debug!("Replay {}: source has no segments yet", self.block_id),
                Err(e) => warn!(
                    "Replay {}: index of {} unavailable: {:#}",
                    self.block_id,
                    self.source.describe(),
                    e
                ),
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(5));
        }
        None
    }

    async fn run(self: Arc<Self>, stop: Arc<AtomicBool>) {
        let Some((first, last)) = self.init(&stop).await else {
            return;
        };
        let mut start = first.start_ns;
        let mut end = last.end_ns;
        let mut seg_ns = last.duration_ns().clamp(S / 5, 5 * S);
        self.publish_extent(start, end);
        self.stats().set_segment_ns(seg_ns);
        let mut coverage = Coverage::default();
        for seg in [&first, &last] {
            coverage.add_listed(seg.start_ns, seg.end_ns);
            coverage.add_media(seg.start_ns, seg.end_ns, self.tolerance());
        }
        self.store.insert([first, last]);

        let mut chunks = ChunkState::default();
        let mut inflight: HashSet<i64> = HashSet::new();
        let mut list_failed: Backoff<i64> = Backoff::new(LIST_RETRY, LIST_RETRY_MAX);
        let mut failed: Backoff<i64> = Backoff::new(FETCH_RETRY, FETCH_RETRY_MAX);
        // When a late segment was last logged (at most one warning a second).
        let mut last_late_warn: Option<Instant> = None;
        let mut jobs: JoinSet<(anyhow::Result<Vec<u8>>, Duration)> = JoinSet::new();
        // The segment of each fetch task, also when the task panics.
        let mut tasks: HashMap<tokio::task::Id, Arc<Segment>> = HashMap::new();
        // Held polls start at once, so one is waiting from the start.
        let mut next_poll = Instant::now()
            + if self.long_poll_ms > 0 {
                Duration::ZERO
            } else {
                Duration::from_nanos(seg_ns as u64)
            };
        let mut next_first = Instant::now() + self.first_every;
        // Segments whose media the store no longer has (deleted by
        // retention): not fetched again, dropped from the index.
        let mut gone: HashSet<i64> = HashSet::new();
        // A gone segment asks for the start before the next regular lookup.
        let mut start_moved = false;
        let mut last_first = Instant::now();
        let mut holes: Backoff<i64> = Backoff::new(HOLE_RETRY, HOLE_RETRY_MAX);
        let mut poll_failures: u32 = 0;
        // The live poll's requests run as tasks of their own, so a slow
        // gateway does not hold up the fetches and their collection.
        let mut poll_job: Job<(anyhow::Result<Since>, Duration)> = Job::default();
        let mut long_poll = LongPoll::new(self.long_poll_ms);
        // The running poll: when it started, the edge it was asked from, and
        // its `wait_ms`.
        let mut poll_started = Instant::now();
        let mut poll_edge = end;
        let mut poll_wait = 0u32;
        let mut hole_job: Job<(i64, i64, i64, anyhow::Result<Vec<Segment>>)> = Job::default();
        let mut first_job: Job<anyhow::Result<Option<Segment>>> = Job::default();
        // The listing of one index chunk, and that chunk (for a task that
        // panics) with the live edge when the listing started: the listing
        // knows the source up to there, not up to where the edge has moved
        // since.
        let mut list_job: Job<anyhow::Result<Vec<Segment>>> = Job::default();
        let mut list_job_chunk: (i64, i64) = (0, 0);
        let mut next_view = Instant::now();
        // Coded bytes per second of media, over the recent fetches: the
        // size estimate of a segment not fetched yet.
        let mut bitrate = Bitrate::default();
        // Coverage is pruned when it holds more intervals than this.
        let mut prune_above = MAX_COVERAGE_INTERVALS;

        while !stop.load(Ordering::Relaxed) {
            // Offline (an export on the frame counter) plays a closed range
            // of what is recorded, forward: no live poll, no relisting of
            // holes that might still fill, no listing towards the far end of
            // a hole the cursor is not in. Each listing holds up the fetches.
            let on_clock = self.timeline.time_source() == TimeSource::Clock;
            let grows = self.source.may_grow() && on_clock;
            // Where the group is, or this angle's start before it knows.
            let rt = self.timeline.now_rt();
            // In this source's own time (the group's minus the trim).
            let (cursor, speed) = match self.aim() {
                Some(t) => (t - self.stats().offset_ns(), 1.0),
                None => self
                    .timeline
                    .cursor_tai(rt)
                    .map_or((start, 0.0), |(t, v)| (t - self.stats().offset_ns(), v)),
            };
            let forward = speed >= 0.0;
            // Offline play only goes forward: nothing behind the cursor is
            // needed again.
            let lo = cursor
                - if !on_clock {
                    0
                } else if forward {
                    self.behind_ns
                } else {
                    self.ahead_ns
                };
            let hi = cursor
                + if forward {
                    self.ahead_ns
                } else {
                    self.behind_ns
                };

            // Live edge, at segment cadence.
            if let Some(r) = poll_job.finished().await {
                let (r, took) = match r {
                    Ok(done) => done,
                    Err(e) => (Err(anyhow::Error::from(e)), Duration::ZERO),
                };
                match r {
                    Ok(newest) => {
                        poll_failures = 0;
                        let news = newest.segs.iter().any(|s| s.end_ns > poll_edge);
                        if long_poll.answered(poll_wait, took, news, Instant::now()) {
                            info!(
                                "Replay {}: the gateway answered a held live poll at once ({} ms): not holding polls, at segment cadence for {} s",
                                self.block_id,
                                took.as_millis(),
                                LONG_POLL_RETRY.as_secs()
                            );
                            next_poll = poll_started + Duration::from_nanos(seg_ns as u64);
                        }
                        if let Some((new_end, new_seg_ns, page_from)) =
                            self.merge_newest(end, newest, &mut coverage)
                        {
                            seg_ns = new_seg_ns;
                            self.stats().set_segment_ns(seg_ns);
                            if new_end > end {
                                end = new_end;
                                self.publish_extent(start, end);
                            }
                            if hole_job.is_idle() {
                                if let Some((key, a, b)) =
                                    late_hole(end, page_from, &coverage, &mut holes)
                                {
                                    let source = Arc::clone(&self.source);
                                    hole_job
                                        .spawn(async move { (key, a, b, source.list(a, b).await) });
                                }
                            }
                        }
                    }
                    Err(e) => {
                        poll_failures = poll_failures.saturating_add(1);
                        if worth_warning(poll_failures) {
                            warn!(
                                "Replay {}: live poll failed (attempt {}): {:#}",
                                self.block_id, poll_failures, e
                            );
                        } else {
                            debug!(
                                "Replay {}: live poll failed (attempt {}): {:#}",
                                self.block_id, poll_failures, e
                            );
                        }
                        if long_poll.failed(poll_wait, poll_failures, Instant::now()) {
                            info!(
                                "Replay {}: live polls that ask the gateway to hold fail: polling plainly for {} s",
                                self.block_id,
                                LONG_POLL_RETRY.as_secs()
                            );
                        }
                        next_poll = Instant::now() + live_poll_retry(seg_ns, poll_failures);
                    }
                }
            }
            if let Some(r) = hole_job.finished().await {
                match r {
                    Ok((key, a, b, r)) => self.merge_hole(key, a, b, r, &mut coverage, &mut holes),
                    Err(e) => debug!("Replay {}: hole listing task: {}", self.block_id, e),
                }
            }
            if let Some(Ok(Ok(Some(f)))) = first_job.finished().await {
                if f.start_ns > start {
                    self.retire_before(f.start_ns, start, &mut coverage, &mut gone);
                }
                start = f.start_ns;
                // The first segment is kept in the index (see the eviction
                // below), as at the start.
                coverage.add_listed(f.start_ns, f.end_ns);
                coverage.add_media(f.start_ns, f.end_ns, self.tolerance());
                self.store.insert_new([f]);
                self.publish_extent(start, end);
            }
            if grows && poll_job.is_idle() && Instant::now() >= next_poll {
                let now = Instant::now();
                // Held: the next one goes out as soon as this one is back (so
                // one is always waiting at the gateway), with a floor. Plain:
                // at segment cadence.
                poll_wait = long_poll.wait_ms(now);
                next_poll = now
                    + if poll_wait > 0 {
                        LONG_POLL_FLOOR
                    } else {
                        Duration::from_nanos(seg_ns as u64)
                    };
                poll_started = now;
                poll_edge = end;
                let (source, wait) = (Arc::clone(&self.source), poll_wait);
                poll_job.spawn(async move {
                    let t0 = Instant::now();
                    let r = source
                        .newest_live(poll_edge, LIVE_POLL_PAGE, LIVE_POLL_PAGES, wait)
                        .await;
                    (r, t0.elapsed())
                });
            }
            let first_due = (grows && Instant::now() >= next_first)
                || (start_moved && last_first.elapsed() >= FIRST_POLL_MIN);
            if first_due && first_job.is_idle() {
                next_first = Instant::now() + self.first_every;
                last_first = Instant::now();
                start_moved = false;
                let source = Arc::clone(&self.source);
                first_job.spawn(async move { source.first().await });
            }

            // Index chunks: one listing at a time, as a task of its own, so a
            // slow or hanging gateway holds up neither the live poll nor the
            // fetches (a listing awaited here stopped the edge for as long
            // as it took, up to the client's timeout).
            if let Some(r) = list_job.finished().await {
                let (c, listed_to) = list_job_chunk;
                let r = r.unwrap_or_else(|e| Err(anyhow::anyhow!("listing task: {}", e)));
                self.apply_listing(
                    c,
                    r,
                    (start, listed_to),
                    &mut chunks,
                    &mut list_failed,
                    &mut coverage,
                );
            }
            if list_job.is_idle() {
                let now = Instant::now();
                // The chunks covering the window first.
                let in_window = (chunk_of(lo.max(start))..=chunk_of(hi.min(end - 1))).find(|&c| {
                    if chunks.listed.contains(&c) && !chunks.dirty.contains(&c) {
                        // A listed chunk is listed again only while it has a
                        // hole that may still fill: a source that grows can
                        // register media late, or a live poll that fell
                        // behind skipped a stretch of it.
                        let (a, b) = ((c * CHUNK_NS).max(start), ((c + 1) * CHUNK_NS).min(end));
                        if !(grows && coverage.has_hole(a, b) && chunks.relist_due(c, now)) {
                            return false;
                        }
                    }
                    list_failed.ready(&c, now)
                });
                // Else a hole near the window whose other end the index has
                // not reached: one more chunk towards it.
                let resolve = on_clock
                    || coverage
                        .hole_at(cursor, (start, end))
                        .is_some_and(|h| h.start.is_none() || h.end.is_none());
                let next = in_window.or_else(|| {
                    resolve
                        .then(|| coverage.to_resolve(cursor, lo, hi, (start, end)))
                        .flatten()
                        .map(chunk_of)
                        .filter(|c| list_failed.ready(c, now))
                });
                if let Some(c) = next {
                    list_job_chunk = (c, end);
                    let source = Arc::clone(&self.source);
                    list_job
                        .spawn(async move { source.list(c * CHUNK_NS, (c + 1) * CHUNK_NS).await });
                }
            }

            // In a hole: the segment before it holds the picture.
            let hold = coverage.hole_at(cursor, (start, end)).and_then(|h| {
                let a = h.start?;
                let tol = self.tolerance();
                let seg = lock(&self.store.index)
                    .range(..a)
                    .next_back()
                    .map(|(_, s)| Arc::clone(s))
                    .filter(|s| s.end_ns + tol >= a)?;
                Some(Hold {
                    seg,
                    hole: (a, h.end.unwrap_or(h.listed.1)),
                })
            });
            let hold_key = hold.as_ref().map(|h| h.seg.start_ns);
            *lock(&self.store.hold) = hold.clone();

            // Fetch bytes, most urgent first, as far as the budget goes.
            let window = self.store.segments_in(lo, hi);
            let mut order: Vec<Arc<Segment>> = hold.map(|h| h.seg).into_iter().collect();
            order.extend(
                by_urgency(&window, cursor, forward)
                    .into_iter()
                    .filter(|s| Some(s.start_ns) != hold_key),
            );
            let coded_size = |s: &Segment| -> u64 {
                lock(&self.store.bytes).get(&s.start_ns).map_or(
                    (bitrate.bytes_per_s() * s.duration_ns() as f64 / 1e9) as u64,
                    |(_, b)| b.len() as u64,
                )
            };
            let allowed = within_budget(&order, coded_size, self.coded_budget, MIN_CODED_SEGMENTS);
            for seg in allowed {
                if inflight.len() >= MAX_INFLIGHT {
                    break;
                }
                let key = seg.start_ns;
                if inflight.contains(&key)
                    || gone.contains(&key)
                    || self.store.bytes(key).is_some()
                    || !failed.ready(&key, Instant::now())
                {
                    continue;
                }
                inflight.insert(key);
                let source = Arc::clone(&self.source);
                let task_seg = Arc::clone(&seg);
                let handle = jobs.spawn(async move {
                    let t0 = Instant::now();
                    let r = source.fetch(&task_seg).await;
                    (r, t0.elapsed())
                });
                tasks.insert(handle.id(), seg);
            }

            // Collect finished fetches, or wait a little.
            let wait = tokio::time::sleep(Duration::from_millis(10));
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    done = jobs.join_next_with_id(), if !jobs.is_empty() => {
                        // A panicked task frees its slot and counts as a failure.
                        let (id, r, took) = match done {
                            Some(Ok((id, (r, took)))) => (id, r, took),
                            Some(Err(e)) => {
                                (e.id(), Err(anyhow::anyhow!("fetch task: {}", e)), Duration::ZERO)
                            }
                            None => break,
                        };
                        let Some(seg) = tasks.remove(&id) else { continue };
                        inflight.remove(&seg.start_ns);
                        let stats = self.stats();
                        stats.fetches.fetch_add(1, Ordering::Relaxed);
                        match r {
                            Ok(bytes) => {
                                stats
                                    .last_fetch_ms
                                    .store(took.as_millis() as u64, Ordering::Relaxed);
                                let attempts = failed.attempts(&seg.start_ns);
                                failed.succeed(&seg.start_ns);
                                // A segment that arrives after the cursor
                                // reached it is a hole at its time: the
                                // picture held and the audio gapped. Say how
                                // late, to line freezes up with the log.
                                if grows
                                    && speed > 0.0
                                    && cursor >= seg.start_ns
                                    && cursor < seg.end_ns
                                    && last_late_warn
                                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                                {
                                    last_late_warn = Some(Instant::now());
                                    warn!(
                                        "Replay {}: segment {} was missing at its time: late by {} ms (fetch {} ms, {} failed attempts)",
                                        self.block_id,
                                        seg.object_id,
                                        (cursor - seg.start_ns) / 1_000_000,
                                        took.as_millis(),
                                        attempts
                                    );
                                }
                                bitrate.add(bytes.len(), seg.duration_ns());
                                lock(&self.store.bytes)
                                    .insert(seg.start_ns, (seg.end_ns, Arc::new(bytes)));
                            }
                            Err(e) if is_gone(&e) => {
                                // Deleted from the store (retention): not an
                                // error to retry. Drop it from the index and
                                // look up where the source starts now.
                                debug!(
                                    "Replay {}: segment {} is gone from the store: {:#}",
                                    self.block_id, seg.object_id, e
                                );
                                failed.succeed(&seg.start_ns);
                                stats.gone_segments.fetch_add(1, Ordering::Relaxed);
                                gone.insert(seg.start_ns);
                                lock(&self.store.index).remove(&seg.start_ns);
                                start_moved = true;
                            }
                            Err(e) => {
                                stats.fetch_errors.fetch_add(1, Ordering::Relaxed);
                                let attempts = failed.fail(seg.start_ns, Instant::now());
                                if worth_warning(attempts) {
                                    warn!(
                                        "Replay {}: fetch of {} failed (attempt {}): {:#}",
                                        self.block_id, seg.object_id, attempts, e
                                    );
                                } else {
                                    debug!(
                                        "Replay {}: fetch of {} failed (attempt {}): {:#}",
                                        self.block_id, seg.object_id, attempts, e
                                    );
                                }
                                // URLs may have expired: list the chunk again.
                                chunks.relist_after_fetch_error(
                                    chunk_of(seg.start_ns),
                                    Instant::now(),
                                );
                            }
                        }
                    }
                    _ = &mut wait => break,
                }
            }

            // Evict what is far from the cursor: segments that do not overlap
            // the window plus a margin. By overlap, not by start: a long
            // segment holding the cursor started long before the window.
            let margin = seg_ns;
            {
                let mut bytes = lock(&self.store.bytes);
                bytes.retain(|start, (end, _)| {
                    (*end > lo - margin && *start < hi + margin) || Some(*start) == hold_key
                });
                // Over the byte budget: keep the most urgent that fit, the
                // same ones the fetch above stops at.
                let total: u64 = bytes.values().map(|(_, b)| b.len() as u64).sum();
                if total > self.coded_budget {
                    let size =
                        |s: &Segment| bytes.get(&s.start_ns).map_or(0, |(_, b)| b.len() as u64);
                    let fit: HashSet<i64> =
                        within_budget(&order, size, self.coded_budget, MIN_CODED_SEGMENTS)
                            .iter()
                            .map(|s| s.start_ns)
                            .collect();
                    bytes.retain(|start, _| fit.contains(start) || Some(*start) == hold_key);
                }
            }
            let cc = chunk_of(cursor);
            let keep = |c: i64| (c - cc).abs() <= KEEP_CHUNKS;
            chunks.listed.retain(|c| keep(*c));
            chunks.dirty.retain(|c| keep(*c));
            chunks.listed_at.retain(|c, _| keep(*c));
            chunks.holed.retain(|c, _| keep(*c));
            if coverage.intervals() > prune_above {
                coverage.retain_within(&[
                    (cursor - COVERAGE_KEEP_NS, cursor + COVERAGE_KEEP_NS),
                    (end - COVERAGE_KEEP_NS, end),
                ]);
                // What is kept may still be over the limit (a source with
                // many holes): prune again only once it has grown by half
                // the limit, not on every pass of the loop.
                prune_above = next_prune(coverage.intervals());
            }
            list_failed.retain(|c| keep(*c));
            let near: HashSet<i64> = self
                .store
                .segments_in(lo - margin, hi + margin)
                .iter()
                .map(|s| s.start_ns)
                .collect();
            failed.retain(|k| near.contains(k));
            // Gone segments are no longer in the index: kept as long as their
            // chunk would be, in case a stale listing names them again.
            gone.retain(|k| *k >= start && keep(chunk_of(*k)));
            {
                let mut index = lock(&self.store.index);
                index.retain(|k, _| keep(chunk_of(*k)) || *k == start || Some(*k) == hold_key);
                self.stats()
                    .index_segments
                    .store(index.len() as u64, Ordering::Relaxed);
                if Instant::now() >= next_view {
                    next_view = Instant::now() + INDEX_VIEW_EVERY;
                    let mut view = coverage.view((start, end), self.tolerance());
                    if self.source.may_grow() {
                        // Holes near the live edge may still fill with
                        // segments registered late: not gaps yet.
                        let settled = end - LIVE_BACKFILL_NS;
                        view.gaps.retain(|g| g.1 <= settled);
                    }
                    lock(&self.stats).set_index_view(view);
                }
            }
            self.stats()
                .fetched_segments
                .store(lock(&self.store.bytes).len() as u64, Ordering::Relaxed);
        }
        jobs.abort_all();
    }

    /// Merge a live poll's newest segments (read back to the edge `end`
    /// the index knew) into the index. Returns the new end, the segment
    /// length and where the page's knowledge of the source starts, `None`
    /// when the source has nothing.
    fn merge_newest(
        &self,
        end: i64,
        newest: Since,
        coverage: &mut Coverage,
    ) -> Option<(i64, i64, i64)> {
        let (first, last) = (newest.segs.first()?, newest.segs.last()?);
        let tol = self.tolerance();
        // The page knows the source from its oldest segment to its newest
        // (and from `end` on when it reached it), not the stretch before.
        let page_from = if newest.more {
            first.start_ns
        } else {
            first.start_ns.min(end)
        };
        let new_end = last.end_ns.max(end);
        let seg_ns = last.duration_ns();
        coverage.add_listed(page_from, new_end);
        for s in &newest.segs {
            coverage.add_media(s.start_ns, s.end_ns, tol);
        }
        self.store.insert_new(newest.segs);
        if newest.more {
            // The stretch skipped is listed by chunk when the cursor comes
            // near it (a listed chunk with a hole is listed again).
            debug!(
                "Replay {}: live poll fell behind, the stretch before the edge is a hole",
                self.block_id
            );
        }
        Some((new_end, seg_ns.clamp(S / 5, 5 * S), page_from))
    }

    /// Merge the listing of hole `key` (listed over `[a, b)`) behind the
    /// live edge, and back off from it while it stays open.
    fn merge_hole(
        &self,
        key: i64,
        a: i64,
        b: i64,
        listed: anyhow::Result<Vec<Segment>>,
        coverage: &mut Coverage,
        holes: &mut Backoff<i64>,
    ) {
        match listed {
            Ok(segs) => {
                let tol = self.tolerance();
                coverage.add_listed(a, b);
                for s in &segs {
                    coverage.add_media(s.start_ns, s.end_ns, tol);
                }
                self.store.insert_new(segs);
            }
            Err(e) => debug!(
                "Replay {}: listing a hole behind the live edge failed: {:#}",
                self.block_id, e
            ),
        }
        if coverage.gaps_in(a, b).iter().any(|g| g.0 == key) {
            holes.fail(key, Instant::now());
        }
    }

    /// The longest seam that is not a gap, for this source's frame rate.
    fn tolerance(&self) -> i64 {
        seam_tolerance(self.stats().grid().map(|g| g.frame_ns()))
    }

    /// Take the listing `r` of index chunk `c` into the index and the
    /// coverage, or note its failure. `extent` is the source, start to end,
    /// as it was when the listing started: an edge that moved while it was
    /// in flight is not known to the listing, and the stretch between is
    /// not a hole.
    fn apply_listing(
        &self,
        c: i64,
        r: anyhow::Result<Vec<Segment>>,
        extent: (i64, i64),
        chunks: &mut ChunkState,
        list_failed: &mut Backoff<i64>,
        coverage: &mut Coverage,
    ) {
        match r {
            Ok(segs) => {
                // The listing knows the source up to its end then, not the
                // rest of the chunk: media written there later is not a hole.
                let known_end = segs.iter().map(|s| s.end_ns).fold(extent.1, i64::max);
                coverage.add_listed(c * CHUNK_NS, ((c + 1) * CHUNK_NS).min(known_end));
                let tol = self.tolerance();
                for seg in &segs {
                    coverage.add_media(seg.start_ns, seg.end_ns, tol);
                }
                self.store.insert(segs);
                let (a, b) = (
                    (c * CHUNK_NS).max(extent.0),
                    ((c + 1) * CHUNK_NS).min(extent.1),
                );
                chunks.note_hole(c, coverage.has_hole(a, b));
                chunks.listed.insert(c);
                chunks.dirty.remove(&c);
                chunks.listed_at.insert(c, Instant::now());
                list_failed.succeed(&c);
            }
            Err(e) => {
                let attempts = list_failed.fail(c, Instant::now());
                if worth_warning(attempts) {
                    warn!(
                        "Replay {}: listing failed (attempt {}): {:#}",
                        self.block_id, attempts, e
                    );
                } else {
                    debug!(
                        "Replay {}: listing failed (attempt {}): {:#}",
                        self.block_id, attempts, e
                    );
                }
            }
        }
    }

    /// The source now starts at `new_start`, later than `old_start`: the
    /// store deleted what was before (retention). Forget it: the index, the
    /// fetched bytes and the coverage before the new start. Segments that
    /// reach past it stay.
    fn retire_before(
        &self,
        new_start: i64,
        old_start: i64,
        coverage: &mut Coverage,
        gone: &mut HashSet<i64>,
    ) {
        lock(&self.store.index).retain(|_, s| s.end_ns > new_start);
        lock(&self.store.bytes).retain(|_, (end, _)| *end > new_start);
        coverage.retain_within(&[(new_start, i64::MAX)]);
        gone.retain(|k| *k >= new_start);
        debug!(
            "Replay {}: {} now starts {} ms later (deleted by the store)",
            self.block_id,
            self.source.describe(),
            (new_start - old_start) / 1_000_000
        );
    }

    fn publish_extent(&self, start: i64, end: i64) {
        let stats = lock(&self.stats);
        stats.start_tai.store(start, Ordering::Relaxed);
        stats.end_tai.store(end, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::builtin::mediaplayer::replay::source::{read_newest, Location};
    use std::sync::atomic::AtomicU64;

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

    #[test]
    fn coded_budget_keeps_the_most_urgent() {
        let segs: Vec<_> = (0..6).map(seg).collect();
        let kept = |budget| within_budget(&segs, |_| 10, budget, MIN_CODED_SEGMENTS).len();
        assert_eq!(kept(35), 3);
        assert_eq!(kept(5), MIN_CODED_SEGMENTS);
        assert_eq!(kept(1000), 6);
    }

    #[test]
    fn coverage_pruning_cuts_listed_and_media_alike() {
        let mut c = Coverage::default();
        c.add_listed(0, 100 * S);
        for i in 0..10 {
            // Media with a 1 s hole after each 9 s.
            c.add_media(i * 10 * S, (i * 10 + 9) * S, 0);
        }
        assert_eq!(c.intervals(), 11);
        c.retain_within(&[(42 * S, 61 * S), (55 * S, 70 * S)]);
        assert_eq!(c.listed, vec![(42 * S, 70 * S)]);
        assert_eq!(
            c.media,
            vec![(42 * S, 49 * S), (50 * S, 59 * S), (60 * S, 69 * S)]
        );
        // The holes within are still holes, nothing outside is one.
        let gaps = c.view((0, 100 * S), 1).gaps;
        assert_eq!(gaps, vec![(49 * S, 50 * S), (59 * S, 60 * S)]);
    }

    #[test]
    fn live_poll_retry_grows_to_its_cap() {
        assert_eq!(live_poll_retry(S, 1), Duration::from_secs(2));
        assert_eq!(live_poll_retry(S, 2), Duration::from_secs(4));
        assert_eq!(live_poll_retry(S, 40), LIVE_POLL_RETRY_MAX);
    }

    #[test]
    fn urgency_prefers_direction_of_travel() {
        let segs: Vec<_> = (0..8).map(seg).collect();
        let cursor = 4 * S + S / 2;
        let fw: Vec<i64> = by_urgency(&segs, cursor, true)
            .iter()
            .map(|s| s.start_ns / S)
            .collect();
        assert_eq!(&fw[..4], &[4, 5, 3, 6]);
        let bw: Vec<i64> = by_urgency(&segs, cursor, false)
            .iter()
            .map(|s| s.start_ns / S)
            .collect();
        assert_eq!(&bw[..4], &[4, 3, 5, 2]);
    }

    #[test]
    fn store_finds_segment_containing_window_start() {
        let store = SegmentStore::default();
        store.insert((0..5).map(|i| (*seg(i)).clone()));
        let hit: Vec<i64> = store
            .segments_in(2 * S + 1, 3 * S + 1)
            .iter()
            .map(|s| s.start_ns / S)
            .collect();
        assert_eq!(hit, vec![2, 3]);
        assert!(store.segments_in(10 * S, 11 * S).is_empty());
    }

    /// A source of `n` segments of `len_s` seconds from TAI 100 s, whose
    /// listings and fetches can be made to fail. Counts the calls.
    struct Mock {
        segs: Vec<Segment>,
        list_fails: bool,
        fetch_fails: bool,
        fetch_panics: bool,
        fetch_hangs: bool,
        /// Listings by time take this long (a slow or hanging gateway).
        list_delay: Duration,
        /// When set, how long the listing of `[start, end)` takes, in place
        /// of `list_delay`.
        list_delay_of: Option<Box<dyn Fn(i64, i64) -> Duration + Send + Sync>>,
        /// Listings by time (`list`): the expensive query on a TAMS gateway.
        lists: AtomicU64,
        /// Pages of newest-first listings (`newest`): the cheap one.
        pages: AtomicU64,
        fetches: Mutex<HashMap<i64, u32>>,
        /// A growing source: segments registered while the player runs,
        /// in registration order (not necessarily time order).
        grows: bool,
        live: Mutex<Vec<Segment>>,
        /// Retention: segments that end at or before this are deleted (not
        /// listed, and their objects give 404).
        gone_before: std::sync::atomic::AtomicI64,
        /// A gateway with the long-poll extension: `newest_live` holds the
        /// request while nothing is newer than `after`, up to `wait_ms`.
        holds: bool,
        /// A live poll that asks for a hold fails (a gateway that answers
        /// the extra query parameters with an error).
        rejects_wait: bool,
        /// The live polls that came in: (`after_ns`, `wait_ms`, when).
        live_polls: Mutex<Vec<(i64, u32, Instant)>>,
        /// The `first` calls that came in: (when, the `start_ns` answered).
        first_calls: Mutex<Vec<(Instant, Option<i64>)>>,
    }

    impl Mock {
        fn new(n: i64, len_s: i64, list_fails: bool, fetch_fails: bool) -> Arc<Self> {
            Arc::new(Self::build(n, len_s, list_fails, fetch_fails))
        }

        fn build(n: i64, len_s: i64, list_fails: bool, fetch_fails: bool) -> Self {
            let segs = (0..n)
                .map(|i| Segment {
                    start_ns: (100 + i * len_s) * S,
                    end_ns: (100 + (i + 1) * len_s) * S,
                    ts_offset_ns: 0,
                    object_start_ns: None,
                    object_id: i.to_string(),
                    location: Location::Urls(vec![]),
                })
                .collect();
            Self {
                segs,
                list_fails,
                fetch_fails,
                fetch_panics: false,
                fetch_hangs: false,
                list_delay: Duration::ZERO,
                list_delay_of: None,
                lists: AtomicU64::new(0),
                pages: AtomicU64::new(0),
                fetches: Mutex::new(HashMap::new()),
                grows: false,
                live: Mutex::new(Vec::new()),
                gone_before: std::sync::atomic::AtomicI64::new(i64::MIN),
                holds: false,
                rejects_wait: false,
                live_polls: Mutex::new(Vec::new()),
                first_calls: Mutex::new(Vec::new()),
            }
        }

        /// All segments, in time order.
        fn all(&self) -> Vec<Segment> {
            let mut v = self.segs.clone();
            v.extend(lock(&self.live).iter().cloned());
            let cut = self.gone_before.load(Ordering::Relaxed);
            v.retain(|s| s.end_ns > cut);
            v.sort_by_key(|s| s.start_ns);
            v
        }

        /// Register segment `i` (counted like `build`'s, `len_ms` long).
        fn register(&self, i: i64, len_ms: i64) {
            let ms = 1_000_000;
            lock(&self.live).push(Segment {
                start_ns: 100 * S + i * len_ms * ms,
                end_ns: 100 * S + (i + 1) * len_ms * ms,
                ts_offset_ns: 0,
                object_start_ns: None,
                object_id: i.to_string(),
                location: Location::Urls(vec![]),
            });
        }

        fn fetches_of(&self, start_s: i64) -> u32 {
            lock(&self.fetches)
                .get(&(start_s * S))
                .copied()
                .unwrap_or(0)
        }
    }

    #[async_trait::async_trait]
    impl SourceIndex for Mock {
        fn describe(&self) -> String {
            "mock".into()
        }
        fn may_grow(&self) -> bool {
            self.grows
        }
        async fn info(&self) -> anyhow::Result<SourceInfo> {
            Ok(SourceInfo {
                frame_rate: Some((25, 1)),
                container: None,
                codec: None,
                absolute_time: true,
                audio_ids: None,
            })
        }
        async fn list(&self, start: i64, end: i64) -> anyhow::Result<Vec<Segment>> {
            self.lists.fetch_add(1, Ordering::Relaxed);
            // The store answers with what it held when the query came in,
            // however long the answer takes to arrive.
            let segs: Vec<Segment> = self
                .all()
                .into_iter()
                .filter(|s| s.end_ns > start && s.start_ns < end)
                .collect();
            let delay = self
                .list_delay_of
                .as_ref()
                .map_or(self.list_delay, |f| f(start, end));
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if self.list_fails {
                anyhow::bail!("gateway down");
            }
            Ok(segs)
        }
        /// Newest first with paging, as a TAMS store with
        /// `reverse_order=true`: the cursor is the offset from the newest.
        async fn newest(
            &self,
            after: i64,
            page: usize,
            max_pages: usize,
        ) -> anyhow::Result<crate::blocks::builtin::mediaplayer::replay::source::Since> {
            let mut all = self.all();
            all.reverse();
            read_newest(after, page, max_pages, |c: Option<usize>| {
                self.pages.fetch_add(1, Ordering::Relaxed);
                let off = c.unwrap_or(0);
                let got: Vec<Segment> = all.iter().skip(off).take(page).cloned().collect();
                let n = got.len();
                let next = (off + n < all.len()).then_some(off + n);
                async move { Ok((got, n, next)) }
            })
            .await
        }
        async fn newest_live(
            &self,
            after: i64,
            page: usize,
            max_pages: usize,
            wait_ms: u32,
        ) -> anyhow::Result<crate::blocks::builtin::mediaplayer::replay::source::Since> {
            lock(&self.live_polls).push((after, wait_ms, Instant::now()));
            if self.rejects_wait && wait_ms > 0 {
                anyhow::bail!("400 Bad Request: unknown query parameter wait_ms");
            }
            if self.holds && wait_ms > 0 {
                let t0 = Instant::now();
                while self.all().last().is_some_and(|s| s.end_ns <= after)
                    && t0.elapsed() < Duration::from_millis(wait_ms as u64)
                {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            self.newest(after, page, max_pages).await
        }
        async fn first(&self) -> anyhow::Result<Option<Segment>> {
            let at = Instant::now();
            let first = self.all().first().cloned();
            let start = first.as_ref().map(|s| s.start_ns);
            lock(&self.first_calls).push((at, start));
            Ok(first)
        }
        async fn last(&self) -> anyhow::Result<Option<Segment>> {
            Ok(self.all().last().cloned())
        }
        async fn fetch(&self, seg: &Segment) -> anyhow::Result<Vec<u8>> {
            *lock(&self.fetches).entry(seg.start_ns).or_insert(0) += 1;
            if self.fetch_panics {
                panic!("fetch task panics");
            }
            if self.fetch_hangs {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            if self.fetch_fails {
                anyhow::bail!("404");
            }
            if seg.end_ns <= self.gone_before.load(Ordering::Relaxed) {
                return Err(super::super::source::Gone(seg.object_id.clone()).into());
            }
            Ok(vec![0; 16])
        }
    }

    /// Run a fetcher on `mock` (prefetch 2 s) for `run`, after seeking the
    /// group to `seek_s` seconds TAI once the source is known.
    fn run_fetcher(mock: Arc<Mock>, seek_s: Option<i64>, run: Duration) {
        run_fetcher_until(mock, seek_s, run, || false);
    }

    /// Like `run_fetcher`, but returns as soon as `done()` holds (polled every
    /// 5 ms) and otherwise after `limit`. For waiting on an event whose timing
    /// depends on the host (backoff plus a loaded CI runner).
    fn run_fetcher_until(
        mock: Arc<Mock>,
        seek_s: Option<i64>,
        limit: Duration,
        done: impl Fn() -> bool,
    ) {
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let stats = Arc::new(PlayerStats::new("p"));
        timeline.register_player(&stats);
        let fetcher = Arc::new(Fetcher::new(
            "p",
            mock,
            Arc::clone(&timeline),
            Arc::clone(&stats),
            2,
        ));
        let stop = Arc::new(AtomicBool::new(false));
        Arc::clone(&fetcher).spawn(Arc::clone(&stop));
        let t0 = Instant::now();
        while stats.extent().is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(t) = seek_s {
            timeline
                .apply_at(
                    super::super::timeline::Command::Seek {
                        to: strom_types::replay::ReplayTarget::t(t * 1_000_000_000),
                        speed: None,
                    },
                    timeline.now_rt(),
                )
                .unwrap();
        }
        let t0 = Instant::now();
        while !done() && t0.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn gaps_are_holes_in_the_source_not_in_the_listing() {
        let tol = seam_tolerance(Some(20e6));
        let ms = 1_000_000;
        // 1 s segments 0..30 s, a 93 s hole, then 123..140 s. Segments
        // meet with seams of up to 18 ms (writer jitter): not gaps.
        let mut segs: Vec<(i64, i64)> = (0..30).map(|i| (i * S, (i + 1) * S)).collect();
        segs[5].1 -= 18 * ms;
        segs.extend((123..140).map(|i| (i * S, (i + 1) * S)));
        let list = |cov: &mut Coverage, c: i64| {
            let (cs, ce) = (c * CHUNK_NS, (c + 1) * CHUNK_NS);
            cov.add_listed(cs, ce.min(140 * S));
            for &(s, e) in segs.iter().filter(|(s, e)| *e > cs && *s < ce) {
                cov.add_media(s, e, tol);
            }
        };
        let extent = (0, 140 * S);
        let mut cov = Coverage::default();
        // Listed around the start and the end only: the hole is not known
        // from end to end, so nothing is said about it (no clipped pieces,
        // no false gaps at the listing's edges).
        list(&mut cov, 0);
        list(&mut cov, 6);
        let v = cov.view(extent, tol);
        assert_eq!(v.listed, vec![(0, 20 * S), (120 * S, 140 * S)]);
        assert!(v.gaps.is_empty(), "{:?}", v.gaps);
        // The edges inside the hole are open: listing goes on towards them,
        // nearest the cursor first.
        assert_eq!(
            cov.to_resolve(10 * S, 9 * S, 12 * S, extent),
            Some(120 * S - 1)
        );
        list(&mut cov, 1);
        // The cursor in the hole: its start is known, its end not yet.
        let h = cov.hole_at(35 * S, extent).unwrap();
        assert_eq!((h.start, h.end), (Some(30 * S), None));
        for c in 2..6 {
            list(&mut cov, c);
        }
        // Listed from end to end in six listings: one gap of 93 s.
        let v = cov.view(extent, tol);
        assert_eq!(v.listed, vec![extent]);
        assert_eq!(v.gaps, vec![(30 * S, 123 * S)]);
        assert_eq!(cov.to_resolve(10 * S, 9 * S, 12 * S, extent), None);
        let h = cov.hole_at(35 * S, extent).unwrap();
        assert_eq!((h.start, h.end), (Some(30 * S), Some(123 * S)));
        assert_eq!(cov.hole_at(10 * S, extent), None);
        assert_eq!(cov.hole_at(5 * S + 990 * ms, extent), None, "a seam");
        assert_eq!(cov.hole_at(141 * S, extent), None, "past the end");
        // A single missing frame is a gap.
        let mut cov = Coverage::default();
        cov.add_listed(0, 2 * S);
        cov.add_media(0, S, tol);
        cov.add_media(S + 20 * ms, 2 * S, tol);
        assert_eq!(cov.view((0, 2 * S), tol).gaps, vec![(S, S + 20 * ms)]);
    }

    #[test]
    fn fetcher_reports_a_long_hole_whole() {
        // 1 s segments 100..110 s and 203..220 s TAI: a 93 s hole across
        // five index chunks, the cursor at the start (2 s window).
        let mut mock = Mock::build(120, 1, false, false);
        mock.segs
            .retain(|s| s.start_ns < 110 * S || s.start_ns >= 203 * S);
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let stats = Arc::new(PlayerStats::new("p"));
        timeline.register_player(&stats);
        let fetcher = Arc::new(Fetcher::new(
            "p",
            Arc::new(mock),
            timeline,
            Arc::clone(&stats),
            2,
        ));
        let stop = Arc::new(AtomicBool::new(false));
        Arc::clone(&fetcher).spawn(Arc::clone(&stop));
        let t0 = Instant::now();
        while stats.index_view().gaps.is_empty() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
        assert_eq!(stats.index_view().gaps, vec![(110 * S, 203 * S)]);
    }

    #[test]
    fn a_seek_into_a_hole_fetches_the_segment_before_it() {
        // 1 s segments 100..110 s and 203..220 s; seek to 150 s, 40 s into
        // the hole: far behind the fetch window.
        let mut mock = Mock::build(120, 1, false, false);
        mock.segs
            .retain(|s| s.start_ns < 110 * S || s.start_ns >= 203 * S);
        let mock = Arc::new(mock);
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let stats = Arc::new(PlayerStats::new("p"));
        timeline.register_player(&stats);
        let fetcher = Arc::new(Fetcher::new(
            "p",
            mock.clone(),
            Arc::clone(&timeline),
            Arc::clone(&stats),
            2,
        ));
        let stop = Arc::new(AtomicBool::new(false));
        Arc::clone(&fetcher).spawn(Arc::clone(&stop));
        let t0 = Instant::now();
        while stats.extent().is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        timeline
            .apply_at(
                super::super::timeline::Command::Seek {
                    to: strom_types::replay::ReplayTarget::t(150 * 1_000_000_000),
                    speed: None,
                },
                timeline.now_rt(),
            )
            .unwrap();
        let t0 = Instant::now();
        // The hole's end comes as the listing reaches it.
        let closed = || fetcher.store.hold().is_some_and(|h| h.hole.1 == 203 * S);
        while (!closed() || mock.fetches_of(109) == 0) && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
        let h = fetcher.store.hold().expect("in a hole");
        assert_eq!(h.seg.start_ns, 109 * S);
        assert_eq!(h.hole, (110 * S, 203 * S));
        assert!(fetcher.store.bytes(109 * S).is_some());
    }

    #[test]
    fn a_listed_edge_on_a_segment_boundary_is_not_followed() {
        // Segments that start or end on a chunk edge: nothing to resolve.
        let mut cov = Coverage::default();
        cov.add_listed(20 * S, 40 * S);
        cov.add_media(20 * S, 40 * S, MIN_GAP_NS);
        assert_eq!(cov.to_resolve(30 * S, 29 * S, 32 * S, (0, 100 * S)), None);
    }

    #[test]
    fn failing_listing_backs_off() {
        let mock = Mock::new(10, 1, true, false);
        run_fetcher(Arc::clone(&mock), None, Duration::from_millis(1500));
        // 250 + 500 + 1000 ms: a handful, not one per 10 ms loop.
        let lists = mock.lists.load(Ordering::Relaxed);
        assert!((1..=5).contains(&lists), "{} listings", lists);
    }

    #[test]
    fn failing_fetch_backs_off_and_relists_rarely() {
        let mock = Mock::new(10, 1, false, true);
        run_fetcher(Arc::clone(&mock), None, Duration::from_millis(2000));
        // 500 + 1000 ms: three attempts at most in 2 s (a fixed 500 ms retry
        // makes four or five).
        let n = mock.fetches_of(100);
        assert!((1..=3).contains(&n), "{} fetches", n);
        // The chunk is listed once, and at most once more for the failures.
        let lists = mock.lists.load(Ordering::Relaxed);
        assert!(lists <= 2, "{} listings", lists);
    }

    #[test]
    fn long_segment_under_the_cursor_is_fetched_once() {
        // 10 s segments, cursor 8 s into the first: the segment started more
        // than behind + margin before the cursor, but holds it.
        let mock = Mock::new(3, 10, false, false);
        run_fetcher(Arc::clone(&mock), Some(108), Duration::from_millis(1000));
        assert_eq!(mock.fetches_of(100), 1);
    }

    #[test]
    fn panicked_fetch_is_retried() {
        let mock = Arc::new(Mock {
            fetch_panics: true,
            ..Mock::build(10, 1, false, false)
        });
        // The slot is freed and the segment retried after its backoff. Wait for
        // the retry up to a generous deadline instead of a fixed run time: it
        // fails only if the count stays at 1 until the deadline.
        run_fetcher_until(Arc::clone(&mock), None, Duration::from_secs(10), || {
            mock.fetches_of(100) >= 2
        });
        assert!(mock.fetches_of(100) >= 2);
    }

    #[test]
    fn stop_ends_the_fetcher_during_a_slow_request() {
        let mock = Arc::new(Mock {
            fetch_hangs: true,
            ..Mock::build(10, 1, false, false)
        });
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let stats = Arc::new(PlayerStats::new("p"));
        timeline.register_player(&stats);
        let fetcher = Arc::new(Fetcher::new("p", mock.clone(), timeline, stats, 2));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = Arc::clone(&fetcher).spawn(Arc::clone(&stop)).unwrap();
        let t0 = Instant::now();
        while mock.fetches_of(100) == 0 && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::Relaxed);
        let t1 = Instant::now();
        while !handle.is_finished() && t1.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.is_finished());
        assert!(t1.elapsed() < Duration::from_secs(1));
    }

    /// Index of the first live segment in the growing mock: 30 s after the
    /// first, in another index chunk than the cursor (which stays at the
    /// start), so only the live poll indexes the edge.
    const LIVE0: i64 = 150;

    /// A growing mock with segment 0 and the live segments `[LIVE0,
    /// LIVE0 + n)` of `len_ms` from TAI 100 s, and a fetcher on it.
    fn live_fetcher(n: i64, len_ms: i64) -> (Arc<Mock>, Arc<Fetcher>, Arc<AtomicBool>) {
        live_fetcher_from(0, n, len_ms)
    }

    /// As [`live_fetcher`], with the segments `[1, before)` too: from
    /// `LIVE0` on there is no hole in the source.
    fn live_fetcher_from(
        before: i64,
        n: i64,
        len_ms: i64,
    ) -> (Arc<Mock>, Arc<Fetcher>, Arc<AtomicBool>) {
        live_fetcher_long(before, n, len_ms, false, LONG_POLL_DEFAULT_MS)
    }

    /// As [`live_fetcher_from`], on a gateway that `holds` long-polls or not,
    /// and a fetcher that asks for a hold of `long_ms`.
    fn live_fetcher_long(
        before: i64,
        n: i64,
        len_ms: i64,
        holds: bool,
        long_ms: u32,
    ) -> (Arc<Mock>, Arc<Fetcher>, Arc<AtomicBool>) {
        live_fetcher_gateway(before, n, len_ms, holds, false, long_ms)
    }

    /// As [`live_fetcher_long`], on a gateway that may also reject a hold
    /// request (`rejects_wait`).
    fn live_fetcher_gateway(
        before: i64,
        n: i64,
        len_ms: i64,
        holds: bool,
        rejects_wait: bool,
        long_ms: u32,
    ) -> (Arc<Mock>, Arc<Fetcher>, Arc<AtomicBool>) {
        let mock = Arc::new(Mock {
            grows: true,
            holds,
            rejects_wait,
            ..Mock::build(0, 1, false, false)
        });
        mock.register(0, len_ms);
        for i in (1..before).chain(LIVE0..LIVE0 + n) {
            mock.register(i, len_ms);
        }
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let stats = Arc::new(PlayerStats::new("p"));
        timeline.register_player(&stats);
        let mut fetcher = Fetcher::new("p", mock.clone(), timeline, stats, 2);
        fetcher.long_poll_ms = long_ms;
        let fetcher = Arc::new(fetcher);
        let stop = Arc::new(AtomicBool::new(false));
        Arc::clone(&fetcher).spawn(Arc::clone(&stop));
        (mock, fetcher, stop)
    }

    /// Wait until the fetcher's index has the live segments `[LIVE0,
    /// LIVE0 + n)` of `len_ms`, or 5 s. The ones it has, counted from LIVE0.
    fn wait_indexed(f: &Fetcher, n: i64, len_ms: i64) -> Vec<i64> {
        let ms = 1_000_000;
        let at = |i: i64| 100 * S + i * len_ms * ms;
        let t0 = Instant::now();
        loop {
            let have: Vec<i64> = f
                .store
                .segments_in(at(LIVE0), at(LIVE0 + n))
                .iter()
                .map(|s| (s.start_ns - at(LIVE0)) / (len_ms * ms))
                .collect();
            if have.len() as i64 == n || t0.elapsed() > Duration::from_secs(5) {
                return have;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_hanging_listing_holds_up_neither_the_live_poll_nor_the_fetches() {
        // Every listing by time hangs (a gateway that does not answer, up
        // to the client's 30 s timeout). The live poll still indexes the
        // edge, and the segment at the cursor (known from the start) is
        // fetched.
        let mock = Arc::new(Mock {
            grows: true,
            list_delay: Duration::from_secs(30),
            ..Mock::build(0, 1, false, false)
        });
        mock.register(0, 200);
        mock.register(LIVE0, 200);
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let stats = Arc::new(PlayerStats::new("p"));
        timeline.register_player(&stats);
        let f = Arc::new(Fetcher::new("p", mock.clone(), timeline, stats, 2));
        let stop = Arc::new(AtomicBool::new(false));
        Arc::clone(&f).spawn(Arc::clone(&stop));
        assert_eq!(wait_indexed(&f, 1, 200).len(), 1);
        std::thread::sleep(Duration::from_millis(300));
        for i in 1..4 {
            mock.register(LIVE0 + i, 200);
        }
        let have = wait_indexed(&f, 4, 200);
        let t0 = Instant::now();
        while f.store.bytes(100 * S).is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let fetched = f.store.bytes(100 * S).is_some();
        stop.store(true, Ordering::Relaxed);
        assert!(
            mock.lists.load(Ordering::Relaxed) >= 1,
            "a listing was started"
        );
        assert_eq!(have, (0..4).collect::<Vec<_>>());
        assert!(fetched, "the segment at the cursor was fetched");
    }

    #[test]
    fn an_edge_that_moves_while_a_chunk_is_listed_is_not_a_hole() {
        // The chunk at the live edge is listed while the edge is at E0 (the
        // listing knows the source to there). Meanwhile more segments land
        // than a live poll reads back, so the poll's page starts after E0.
        // Taking the listing in must not claim the stretch from E0 to the
        // page as listed: the source has media there, and a cursor in it
        // would hold a false hole.
        const LEN_MS: i64 = 200;
        let ms = 1_000_000;
        let at = |i: i64| 100 * S + i * LEN_MS * ms;
        let edge_chunk = chunk_of(at(LIVE0));
        let started = Arc::new(AtomicU64::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let mock = {
            let (started, done) = (Arc::clone(&started), Arc::clone(&done));
            Arc::new(Mock {
                grows: true,
                // The first listing that reaches into the edge chunk takes
                // 1.5 s; the rest there hang, so nothing heals the index
                // while it is looked at.
                list_delay_of: Some(Box::new(move |s, e| {
                    let (cs, ce) = (edge_chunk * CHUNK_NS, (edge_chunk + 1) * CHUNK_NS);
                    if e <= cs || s >= ce {
                        return Duration::ZERO;
                    }
                    if started.fetch_add(1, Ordering::Relaxed) == 0 {
                        let done = Arc::clone(&done);
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(1500));
                            done.store(true, Ordering::Relaxed);
                        });
                        Duration::from_millis(1500)
                    } else {
                        Duration::from_secs(30)
                    }
                })),
                ..Mock::build(0, 1, false, false)
            })
        };
        mock.register(0, LEN_MS);
        mock.register(LIVE0, LEN_MS);
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let stats = Arc::new(PlayerStats::new("p"));
        timeline.register_player(&stats);
        let f = Arc::new(Fetcher::new(
            "p",
            mock.clone(),
            Arc::clone(&timeline),
            stats,
            2,
        ));
        let stop = Arc::new(AtomicBool::new(false));
        Arc::clone(&f).spawn(Arc::clone(&stop));
        let seek = |t: i64| {
            timeline
                .apply_at(
                    super::super::timeline::Command::Seek {
                        to: strom_types::replay::ReplayTarget::t(t),
                        speed: Some(0.0),
                    },
                    timeline.now_rt(),
                )
                .unwrap();
        };
        let t0 = Instant::now();
        while f.stats().extent().is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Into the edge segment: its chunk is listed.
        seek(at(LIVE0) + 100 * ms);
        let t0 = Instant::now();
        while started.load(Ordering::Relaxed) == 0 && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            started.load(Ordering::Relaxed) > 0,
            "the edge chunk is listed"
        );
        // More than a poll reads back, at once, while the listing is out.
        let n = 1 + 5 * LIVE_POLL_PAGE as i64;
        {
            let mut live = lock(&mock.live);
            for i in LIVE0 + 1..LIVE0 + n {
                live.push(Segment {
                    start_ns: at(i),
                    end_ns: at(i + 1),
                    ts_offset_ns: 0,
                    object_start_ns: None,
                    object_id: i.to_string(),
                    location: Location::Urls(vec![]),
                });
            }
        }
        let edge = at(LIVE0 + n);
        let t0 = Instant::now();
        while f.stats().extent().map(|e| e.1) != Some(edge) && t0.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let moved = f.stats().extent().map(|e| e.1) == Some(edge);
        let in_flight = !done.load(Ordering::Relaxed);
        // Into the stretch the poll skipped (the source has media there).
        let t = at(LIVE0 + 3) + 100 * ms;
        seek(t);
        let t0 = Instant::now();
        while !done.load(Ordering::Relaxed) && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        // The listing's result taken in, a few loop turns on.
        std::thread::sleep(Duration::from_millis(500));
        let hold = f.store.hold();
        stop.store(true, Ordering::Relaxed);
        assert!(moved, "the live poll moved the edge");
        assert!(in_flight, "while the listing was in flight");
        assert!(
            f.store.segments_in(t, t + 1).is_empty(),
            "the poll skipped the stretch"
        );
        assert_eq!(hold.map(|h| h.hole), None, "no false hole at the cursor");
    }

    #[test]
    fn the_live_poll_asks_the_gateway_to_hold_it_from_the_edge() {
        let (mock, f, stop) = live_fetcher_long(1, 1, 1000, true, 3000);
        assert_eq!(wait_indexed(&f, 1, 1000).len(), 1);
        std::thread::sleep(Duration::from_millis(400));
        stop.store(true, Ordering::Relaxed);
        let polls = lock(&mock.live_polls).clone();
        assert!(!polls.is_empty(), "polled");
        // The edge the index knows: the end of the one live segment.
        let edge = 100 * S + (LIVE0 + 1) * 1000 * 1_000_000;
        assert!(polls
            .iter()
            .all(|(after, wait, _)| *after == edge && *wait == 3000));
    }

    #[test]
    fn the_next_held_poll_goes_out_when_the_last_is_back() {
        // 2 s segments: at segment cadence a new one is seen up to 2 s late.
        let (mock, f, stop) = live_fetcher_long(1, 1, 2000, true, 3000);
        assert_eq!(wait_indexed(&f, 1, 2000).len(), 1);
        std::thread::sleep(Duration::from_millis(300));
        let registered = Instant::now();
        mock.register(LIVE0 + 1, 2000);
        let have = wait_indexed(&f, 2, 2000);
        let seen_after = registered.elapsed();
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        assert_eq!(have.len(), 2);
        assert!(seen_after < Duration::from_millis(600), "{:?}", seen_after);
        // A poll was out, held, from before the registration; one more went
        // out from the new edge right after it (a floor apart).
        let polls = lock(&mock.live_polls).clone();
        let new_edge = 100 * S + (LIVE0 + 2) * 2000 * 1_000_000;
        let after_new: Vec<_> = polls.iter().filter(|(a, _, _)| *a == new_edge).collect();
        assert!(!after_new.is_empty(), "polled from the new edge");
        assert!(after_new[0].2.duration_since(registered) < Duration::from_millis(700));
        for w in polls.windows(2) {
            assert!(w[1].2.duration_since(w[0].2) >= LONG_POLL_FLOOR);
        }
    }

    #[test]
    fn a_gateway_that_does_not_hold_gets_plain_polls_at_cadence() {
        // 200 ms segments; the gateway answers at once, news or not.
        let (mock, f, stop) = live_fetcher_long(1, 1, 200, false, 3000);
        assert_eq!(wait_indexed(&f, 1, 200).len(), 1);
        std::thread::sleep(Duration::from_millis(1500));
        stop.store(true, Ordering::Relaxed);
        let polls = lock(&mock.live_polls).clone();
        let held = polls.iter().filter(|(_, w, _)| *w > 0).count();
        let plain = polls.iter().filter(|(_, w, _)| *w == 0).count();
        // One held poll is how it is found out; then plain at cadence, not
        // at the floor (10 a second).
        assert_eq!(held, 1, "{:?}", polls);
        assert!(plain >= 2, "{:?}", polls);
        assert!(polls.len() <= 12, "{}", polls.len());
    }

    /// Through the real polling loop: a gateway that answers a poll with a hold
    /// request with an error is asked three times, then polled plainly, and
    /// the live edge still arrives.
    #[test]
    fn a_gateway_that_refuses_the_long_form_is_polled_plainly_after_three_errors() {
        let (mock, f, stop) = live_fetcher_gateway(1, 1, 100, false, true, 3000);
        assert_eq!(wait_indexed(&f, 1, 100).len(), 1);
        let t0 = Instant::now();
        while !lock(&mock.live_polls)
            .iter()
            .skip(3)
            .any(|(_, w, _)| *w == 0)
            && t0.elapsed() < Duration::from_secs(8)
        {
            std::thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::Relaxed);
        let polls = lock(&mock.live_polls).clone();
        let held = polls.iter().filter(|(_, w, _)| *w > 0).count();
        assert_eq!(held, 3, "{:?}", polls);
        assert!(polls.iter().any(|(_, w, _)| *w == 0), "{:?}", polls);
    }

    #[test]
    fn long_poll_off_polls_as_before() {
        let (mock, f, stop) = live_fetcher_long(1, 1, 200, true, 0);
        assert_eq!(wait_indexed(&f, 1, 200).len(), 1);
        std::thread::sleep(Duration::from_millis(700));
        stop.store(true, Ordering::Relaxed);
        let polls = lock(&mock.live_polls).clone();
        assert!(!polls.is_empty());
        assert!(polls.iter().all(|(_, w, _)| *w == 0));
    }

    #[test]
    fn long_poll_falls_back_when_the_gateway_refuses_the_long_form() {
        let now = Instant::now();
        let mut lp = LongPoll::new(3000);
        assert!(!lp.failed(3000, 1, now));
        assert!(!lp.failed(3000, 2, now));
        assert_eq!(lp.wait_ms(now), 3000);
        assert!(lp.failed(3000, 3, now));
        assert_eq!(lp.wait_ms(now), 0);
        // A plain poll that fails says nothing about the long form.
        let mut plain = LongPoll::new(3000);
        assert!(!plain.failed(0, 9, now));
        assert_eq!(plain.wait_ms(now), 3000);
    }

    #[test]
    fn long_poll_remembers_a_gateway_that_does_not_hold() {
        let now = Instant::now();
        let mut lp = LongPoll::new(3000);
        assert_eq!(lp.wait_ms(now), 3000);
        // Held for the wait, or news: fine.
        assert!(!lp.answered(3000, Duration::from_millis(3000), false, now));
        assert!(!lp.answered(3000, Duration::from_millis(2800), false, now));
        assert!(!lp.answered(3000, Duration::from_millis(5), true, now));
        assert!(!lp.answered(0, Duration::from_millis(5), false, now));
        assert_eq!(lp.wait_ms(now), 3000);
        // At once and nothing new: not held.
        assert!(lp.answered(3000, Duration::from_millis(5), false, now));
        assert_eq!(lp.wait_ms(now), 0);
        assert_eq!(lp.wait_ms(now + LONG_POLL_RETRY), 3000);
        assert_eq!(LongPoll::new(0).wait_ms(now), 0);
    }

    #[test]
    fn long_poll_detects_a_plain_listing_that_takes_60_to_120_ms() {
        let now = Instant::now();
        // The measured case: a gateway that ignores wait_ms answers in
        // 60-120 ms, which the old fixed 50 ms never caught.
        for ms in [60, 90, 120, 700] {
            let mut lp = LongPoll::new(3000);
            assert!(
                lp.answered(3000, Duration::from_millis(ms), false, now),
                "{}",
                ms
            );
            assert_eq!(lp.wait_ms(now), 0);
        }
        // The share scales with the wait: 25 % of 400 ms is 100 ms.
        let mut lp = LongPoll::new(400);
        assert!(lp.answered(400, Duration::from_millis(90), false, now));
        // A held poll that answers 1 s into 3 s: early, but alone it is fine.
        let mut lp = LongPoll::new(3000);
        assert!(!lp.answered(3000, Duration::from_millis(1000), false, now));
        assert_eq!(lp.wait_ms(now), 3000);
    }

    #[test]
    fn long_poll_falls_back_after_repeated_early_empty_answers() {
        let now = Instant::now();
        let mut lp = LongPoll::new(3000);
        // A gateway that caps its hold at 1.5 s: early each time, no news.
        let early = Duration::from_millis(1500);
        assert!(!lp.answered(3000, early, false, now));
        assert!(!lp.answered(3000, early, false, now));
        assert!(lp.answered(3000, early, false, now));
        assert_eq!(lp.wait_ms(now), 0);
        // News, or a poll held the whole wait, resets the count.
        let mut lp = LongPoll::new(3000);
        assert!(!lp.answered(3000, early, false, now));
        assert!(!lp.answered(3000, early, false, now));
        assert!(!lp.answered(3000, early, true, now));
        assert!(!lp.answered(3000, early, false, now));
        assert!(!lp.answered(3000, early, false, now));
        assert!(!lp.answered(3000, Duration::from_millis(3000), false, now));
        assert!(!lp.answered(3000, early, false, now));
        assert_eq!(lp.wait_ms(now), 3000);
    }

    #[test]
    fn live_poll_takes_every_segment_since_the_edge() {
        // 200 ms segments (the poll runs every 200 ms). Three are registered
        // at once between two polls: polling only the latest misses two.
        let (mock, f, stop) = live_fetcher(1, 200);
        assert_eq!(wait_indexed(&f, 1, 200).len(), 1);
        std::thread::sleep(Duration::from_millis(300));
        for i in 1..4 {
            mock.register(LIVE0 + i, 200);
        }
        let have = wait_indexed(&f, 4, 200);
        // And once more after a pause of a few polls.
        std::thread::sleep(Duration::from_millis(500));
        for i in 4..7 {
            mock.register(LIVE0 + i, 200);
        }
        let have2 = wait_indexed(&f, 7, 200);
        stop.store(true, Ordering::Relaxed);
        assert_eq!(have, (0..4).collect::<Vec<_>>());
        assert_eq!(have2, (0..7).collect::<Vec<_>>());
    }

    #[test]
    fn live_poll_fills_a_segment_registered_late() {
        // Segment 3 is registered after 4: the poll sees 4 first and a hole
        // where 3 goes, and takes 3 on a later poll. Not a gap meanwhile.
        let (mock, f, stop) = live_fetcher(3, 200);
        assert_eq!(wait_indexed(&f, 3, 200).len(), 3);
        mock.register(LIVE0 + 4, 200);
        let t0 = Instant::now();
        while f.stats().extent().map(|e| e.1) != Some(100 * S + (LIVE0 + 5) * 200_000_000)
            && t0.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        // A few polls with the hole open.
        std::thread::sleep(Duration::from_millis(700));
        let ms = 1_000_000;
        let a = 100 * S + LIVE0 * 200 * ms;
        let have: Vec<i64> = f
            .store
            .segments_in(a, a + 1000 * ms)
            .iter()
            .map(|s| (s.start_ns - a) / (200 * ms))
            .collect();
        assert_eq!(have, vec![0, 1, 2, 4]);
        assert_eq!(
            f.stats().index_view().gaps,
            vec![],
            "a hole at the live edge is not a gap yet"
        );
        mock.register(LIVE0 + 3, 200);
        let have = wait_indexed(&f, 5, 200);
        stop.store(true, Ordering::Relaxed);
        assert_eq!(have, (0..5).collect::<Vec<_>>());
    }

    #[test]
    fn live_poll_far_behind_jumps_to_the_edge() {
        // More segments than one poll takes: the index gets the edge, not a
        // stale end that catches up a poll at a time.
        let (mock, f, stop) = live_fetcher(1, 200);
        assert_eq!(wait_indexed(&f, 1, 200).len(), 1);
        // 400 segments of 200 ms: 80 s, more than the pages of one poll
        // and more than the hole listing reaches back.
        let n = LIVE0 + 1 + 400;
        for i in LIVE0 + 1..n {
            mock.register(i, 200);
        }
        let edge = 100 * S + n * 200_000_000;
        let t0 = Instant::now();
        while f.stats().extent().map(|e| e.1) != Some(edge) && t0.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
        assert_eq!(f.stats().extent().map(|e| e.1), Some(edge));
    }

    #[test]
    fn gaps_in_are_whole_holes_between_media() {
        let mut cov = Coverage::default();
        cov.add_media(0, 10 * S, MIN_GAP_NS);
        assert_eq!(cov.gaps_in(0, 20 * S), vec![]);
        cov.add_media(11 * S, 12 * S, MIN_GAP_NS);
        cov.add_media(15 * S, 16 * S, MIN_GAP_NS);
        assert_eq!(
            cov.gaps_in(5 * S, 20 * S),
            vec![(10 * S, 11 * S), (12 * S, 15 * S)]
        );
        // Not clipped, and only those that overlap.
        assert_eq!(cov.gaps_in(13 * S, 14 * S), vec![(12 * S, 15 * S)]);
        assert_eq!(cov.gaps_in(16 * S, 30 * S), vec![]);
    }

    /// Wait until `f` has the live segments `[LIVE0, LIVE0 + n)` with
    /// `len_ms`, and the listings by time stay put for a while (the fetcher
    /// has listed what it found at start).
    fn settle(mock: &Mock, f: &Fetcher, n: i64, len_ms: i64) {
        assert_eq!(wait_indexed(f, n, len_ms).len() as i64, n);
        let t0 = Instant::now();
        loop {
            let l = mock.lists.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(600));
            if mock.lists.load(Ordering::Relaxed) == l || t0.elapsed() > Duration::from_secs(5) {
                return;
            }
        }
    }

    #[test]
    fn live_poll_lists_by_time_only_for_holes() {
        // A source without holes, growing a segment per poll: each poll is
        // one newest-first page, and nothing is listed by time.
        let (mock, f, stop) = live_fetcher_from(LIVE0, 1, 200);
        settle(&mock, &f, 1, 200);
        let (lists, pages) = (
            mock.lists.load(Ordering::Relaxed),
            mock.pages.load(Ordering::Relaxed),
        );
        for i in 1..16 {
            mock.register(LIVE0 + i, 200);
            std::thread::sleep(Duration::from_millis(200));
        }
        let have = wait_indexed(&f, 16, 200);
        let lists = mock.lists.load(Ordering::Relaxed) - lists;
        let pages = mock.pages.load(Ordering::Relaxed) - pages;
        stop.store(true, Ordering::Relaxed);
        assert_eq!(have, (0..16).collect::<Vec<_>>());
        assert_eq!(lists, 0, "no listing by time without a hole");
        assert!(pages >= 10, "a page per poll, got {}", pages);
    }

    #[test]
    fn live_poll_pages_back_to_the_edge() {
        // More new segments than one page between two polls: the poll
        // follows the store's paging back to the edge it knows, and lists
        // nothing by time.
        let (mock, f, stop) = live_fetcher_from(LIVE0, 1, 200);
        settle(&mock, &f, 1, 200);
        let (lists, pages) = (
            mock.lists.load(Ordering::Relaxed),
            mock.pages.load(Ordering::Relaxed),
        );
        let n = 1 + 3 * LIVE_POLL_PAGE as i64;
        for i in 1..n {
            mock.register(LIVE0 + i, 200);
        }
        let have = wait_indexed(&f, n, 200);
        let lists = mock.lists.load(Ordering::Relaxed) - lists;
        let pages = mock.pages.load(Ordering::Relaxed) - pages;
        stop.store(true, Ordering::Relaxed);
        assert_eq!(have, (0..n).collect::<Vec<_>>());
        assert_eq!(lists, 0, "paging, not a listing by time");
        // 24 new segments: three pages of eight, the third reaching the edge.
        assert!(pages >= 3, "followed the pages, got {}", pages);
    }

    #[test]
    fn live_poll_fills_a_late_segment_older_than_the_page() {
        // Segment 3 is registered after 4..=16, so it is older than one
        // page of newest segments: a listing by time of just that hole fills
        // it, a few times at most, and it is not a gap meanwhile.
        let (mock, f, stop) = live_fetcher_from(LIVE0, 3, 200);
        settle(&mock, &f, 3, 200);
        let lists = mock.lists.load(Ordering::Relaxed);
        for i in 4..17 {
            mock.register(LIVE0 + i, 200);
        }
        let edge = 100 * S + (LIVE0 + 17) * 200_000_000;
        let t0 = Instant::now();
        while f.stats().extent().map(|e| e.1) != Some(edge) && t0.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Polls with the hole open: listed by time with backoff.
        std::thread::sleep(Duration::from_millis(1500));
        let a = 100 * S + LIVE0 * 200_000_000;
        assert!(f
            .store
            .segments_in(a + 600_000_000, a + 800_000_000)
            .is_empty());
        assert_eq!(
            f.stats().index_view().gaps,
            vec![],
            "a hole near the live edge is not a gap yet"
        );
        let open = mock.lists.load(Ordering::Relaxed) - lists;
        assert!(
            (1..=3).contains(&open),
            "the hole is listed with backoff, not per poll: {}",
            open
        );
        mock.register(LIVE0 + 3, 200);
        let have = wait_indexed(&f, 17, 200);
        stop.store(true, Ordering::Relaxed);
        assert_eq!(have, (0..17).collect::<Vec<_>>());
    }

    /// A growing mock with `segs` (see [`Mock::build`]) and a fetcher on it,
    /// the group seeked to `seek_s` seconds TAI once the source is known.
    fn growing_fetcher_at(mock: Mock, seek_s: i64) -> (Arc<Mock>, Arc<Fetcher>, Arc<AtomicBool>) {
        let mock = Arc::new(Mock {
            grows: true,
            ..mock
        });
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let stats = Arc::new(PlayerStats::new("p"));
        timeline.register_player(&stats);
        let fetcher = Arc::new(Fetcher::new(
            "p",
            mock.clone(),
            Arc::clone(&timeline),
            stats,
            2,
        ));
        let stop = Arc::new(AtomicBool::new(false));
        Arc::clone(&fetcher).spawn(Arc::clone(&stop));
        let t0 = Instant::now();
        while fetcher.stats().extent().is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        timeline
            .apply_at(
                super::super::timeline::Command::Seek {
                    to: strom_types::replay::ReplayTarget::t(seek_s * 1_000_000_000),
                    speed: None,
                },
                timeline.now_rt(),
            )
            .unwrap();
        (mock, fetcher, stop)
    }

    /// Wait until the index has a segment starting at `at_s` seconds TAI,
    /// or `within`.
    fn wait_for_segment(f: &Fetcher, at_s: i64, within: Duration) -> bool {
        let t0 = Instant::now();
        loop {
            if f.store
                .segments_in(at_s * S, at_s * S + 1)
                .iter()
                .any(|s| s.start_ns == at_s * S)
            {
                return true;
            }
            if t0.elapsed() > within {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_stretch_a_live_poll_skipped_is_listed_when_the_cursor_is_there() {
        // The cursor near the edge (110 s), then an outage: 390 s come at
        // once, more than one poll pages back to. The poll lists the newest
        // and the last minute; the stretch from 110 s is listed when the
        // cursor's chunk, listed before, is listed again for its hole.
        let (mock, f, stop) = growing_fetcher_at(Mock::build(10, 1, false, false), 109);
        assert!(wait_for_segment(&f, 109, Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(300));
        for i in 10..400 {
            mock.register(i, 1000);
        }
        let got = wait_for_segment(&f, 110, Duration::from_secs(5));
        let edge = f.stats().extent().map(|e| e.1);
        stop.store(true, Ordering::Relaxed);
        assert_eq!(edge, Some(500 * S));
        assert!(got, "the skipped stretch near the cursor is listed");
    }

    #[test]
    fn a_segment_registered_long_after_is_listed_when_the_cursor_is_near() {
        // A hole 120..140 s, far behind the edge (300 s), the cursor in it:
        // segments registered there late (an uploader back after an
        // outage) are found by listing the cursor's chunk again, with
        // backoff while the hole stays.
        let mut m = Mock::build(200, 1, false, false);
        m.segs
            .retain(|s| s.start_ns < 120 * S || s.start_ns >= 140 * S);
        let (mock, f, stop) = growing_fetcher_at(m, 125);
        let t0 = Instant::now();
        while f.store.hold().is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let lists = mock.lists.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(3000));
        let relists = mock.lists.load(Ordering::Relaxed) - lists;
        for i in 20..40 {
            mock.register(i, 1000);
        }
        let got = wait_for_segment(&f, 125, Duration::from_secs(6));
        stop.store(true, Ordering::Relaxed);
        assert!(
            (1..=4).contains(&relists),
            "the hole is listed again with backoff: {}",
            relists
        );
        assert!(got, "the late segments are listed");
    }

    #[test]
    fn has_hole_is_any_stretch_without_media() {
        let mut cov = Coverage::default();
        cov.add_media(0, 10 * S, MIN_GAP_NS);
        cov.add_media(12 * S, 20 * S, MIN_GAP_NS);
        assert!(!cov.has_hole(0, 10 * S));
        assert!(!cov.has_hole(13 * S, 20 * S));
        assert!(cov.has_hole(5 * S, 15 * S));
        assert!(cov.has_hole(15 * S, 25 * S));
        assert!(!cov.has_hole(5 * S, 5 * S));
    }

    #[test]
    fn chunk_relist_backs_off_while_the_hole_stays() {
        let mut c = ChunkState::default();
        let t0 = Instant::now();
        c.listed_at.insert(1, t0);
        c.note_hole(1, true);
        assert!(!c.relist_due(1, t0 + Duration::from_millis(900)));
        assert!(c.relist_due(1, t0 + CHUNK_RELIST));
        for _ in 0..10 {
            c.note_hole(1, true);
        }
        assert!(!c.relist_due(1, t0 + CHUNK_RELIST_MAX - Duration::from_millis(1)));
        assert!(c.relist_due(1, t0 + CHUNK_RELIST_MAX));
        c.note_hole(1, false);
        assert!(c.relist_due(1, t0 + CHUNK_RELIST));
    }

    #[test]
    fn bitrate_is_an_average_not_the_last_segment() {
        let mut b = Bitrate::default();
        assert_eq!(b.bytes_per_s(), 0.0);
        // 1 MB/s for a minute, then one tiny segment.
        for _ in 0..60 {
            b.add(1_000_000, S);
        }
        b.add(1_000, S);
        assert!(b.bytes_per_s() > 900_000.0, "{}", b.bytes_per_s());
        // It follows a lasting change.
        for _ in 0..120 {
            b.add(2_000_000, S);
        }
        assert!(b.bytes_per_s() > 1_990_000.0, "{}", b.bytes_per_s());
    }

    #[test]
    fn pruning_waits_for_growth_when_the_kept_part_is_over_the_limit() {
        assert_eq!(next_prune(10), MAX_COVERAGE_INTERVALS);
        assert_eq!(
            next_prune(3000),
            3000 + MAX_COVERAGE_INTERVALS / 2,
            "not every pass of the loop"
        );
    }

    #[test]
    fn chunks_are_floor_divided() {
        assert_eq!(chunk_of(0), 0);
        assert_eq!(chunk_of(CHUNK_NS - 1), 0);
        assert_eq!(chunk_of(-1), -1);
    }

    /// A growing source of 1 s segments from TAI 100 s to 160 s, and a
    /// fetcher on it that looks up the start every `first_every`.
    fn retention_fetcher(
        first_every: Duration,
    ) -> (
        Arc<Mock>,
        Arc<Fetcher>,
        Arc<ReplayTimeline>,
        Arc<AtomicBool>,
    ) {
        let mock = Arc::new(Mock {
            grows: true,
            ..Mock::build(60, 1, false, false)
        });
        let timeline = super::super::timeline::get_or_create(uuid::Uuid::new_v4(), "g");
        let stats = Arc::new(PlayerStats::new("p"));
        timeline.register_player(&stats);
        let mut f = Fetcher::new("p", mock.clone(), Arc::clone(&timeline), stats, 2);
        f.first_every = first_every;
        let f = Arc::new(f);
        let stop = Arc::new(AtomicBool::new(false));
        Arc::clone(&f).spawn(Arc::clone(&stop));
        let t0 = Instant::now();
        while f.stats().extent().is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        timeline
            .apply_at(
                super::super::timeline::Command::FollowLive { on: false },
                timeline.now_rt(),
            )
            .unwrap();
        (mock, f, timeline, stop)
    }

    fn seek_paused(timeline: &ReplayTimeline, t: i64) {
        timeline
            .apply_at(
                super::super::timeline::Command::Seek {
                    to: strom_types::replay::ReplayTarget::t(t),
                    speed: Some(0.0),
                },
                timeline.now_rt(),
            )
            .unwrap();
    }

    fn wait_start(f: &Fetcher, start: i64, within: Duration) -> bool {
        let t0 = Instant::now();
        while f.stats().extent().map(|e| e.0) != Some(start) && t0.elapsed() < within {
            std::thread::sleep(Duration::from_millis(10));
        }
        f.stats().extent().map(|e| e.0) == Some(start)
    }

    #[test]
    fn retention_moves_the_start_and_drops_what_it_removed() {
        // The cursor at the start, its segments fetched. Then the store
        // deletes the first 10 s: the start follows it, and the index, the
        // bytes and the cursor leave what was deleted.
        use std::io::Write;
        let (mock, f, timeline, stop) = retention_fetcher(Duration::from_millis(200));
        let sought_at = Instant::now();
        seek_paused(&timeline, 100 * S + S / 2);
        let t0 = Instant::now();
        while f.store.bytes(100 * S).is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let fetched = f.store.bytes(100 * S).is_some();
        let old_fetch_at = fetched.then(Instant::now);
        let gone_at = Instant::now();
        mock.gone_before.store(110 * S, Ordering::Relaxed);
        let moved = wait_start(&f, 110 * S, Duration::from_secs(5));
        // Past the bound, keep watching only to report when the start moved;
        // the assert below is on `moved`.
        let late = !moved && wait_start(&f, 110 * S, Duration::from_secs(25));
        let moved_at = (moved || late).then(Instant::now);
        // A loop turn after the start moved.
        std::thread::sleep(Duration::from_millis(100));
        let indexed_before = f.store.segments_in(0, 110 * S).len();
        let bytes_before = (100..110)
            .filter(|i| f.store.bytes(i * S).is_some())
            .count();
        let cursor = timeline.tai_at(timeline.now_rt());
        // And the segments at the new start are fetched.
        let t0 = Instant::now();
        while f.store.bytes(110 * S).is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let fetched_new = f.store.bytes(110 * S).is_some();
        let new_fetch_at = fetched_new.then(Instant::now);
        stop.store(true, Ordering::Relaxed);
        // Written on every run (#1914): when each step happened, in ms from
        // setting `gone_before`, negative before it.
        let ms = |t: Instant| match t.checked_duration_since(gone_at) {
            Some(after) => after.as_millis() as i128,
            None => -(gone_at.duration_since(t).as_millis() as i128),
        };
        let first_calls: Vec<_> = lock(&mock.first_calls)
            .iter()
            .map(|&(at, start)| (ms(at), start.map(|s| s / S)))
            .collect();
        let _ = writeln!(
            std::io::stderr(),
            "retention timing (ms from gone_before): seek {}, 100 s fetched {:?}, \
             start moved {:?}, 110 s fetched {:?}, first() calls (ms, start in s) {:?}",
            ms(sought_at),
            old_fetch_at.map(ms),
            moved_at.map(ms),
            new_fetch_at.map(ms),
            first_calls,
        );
        assert!(fetched, "the segment at the old start was fetched");
        assert!(
            moved,
            "the start follows the store: {:?}",
            f.stats().extent()
        );
        assert_eq!(indexed_before, 0, "no deleted segment left in the index");
        assert_eq!(bytes_before, 0, "no bytes of deleted segments kept");
        assert_eq!(
            cursor,
            Some(110 * S),
            "the paused cursor is on the new start"
        );
        assert!(fetched_new, "the new start is fetched");
    }

    #[test]
    fn a_gone_segment_moves_the_start_at_once_and_is_not_retried() {
        // The start is looked up rarely (an hour). The store deletes the
        // first 10 s; a seek into it (the group does not know yet) fetches a
        // segment that is gone: the start is looked up at once, and the
        // segment is not fetched again.
        let (mock, f, timeline, stop) = retention_fetcher(Duration::from_secs(3600));
        mock.gone_before.store(110 * S, Ordering::Relaxed);
        seek_paused(&timeline, 105 * S + S / 2);
        let moved = wait_start(&f, 110 * S, Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(500));
        let tries = mock.fetches_of(105);
        let errors = f.stats().fetch_errors.load(Ordering::Relaxed);
        let gone = f.stats().gone_segments.load(Ordering::Relaxed);
        let cursor = timeline.tai_at(timeline.now_rt());
        stop.store(true, Ordering::Relaxed);
        assert!(
            moved,
            "the start follows the store: {:?}",
            f.stats().extent()
        );
        assert_eq!(tries, 1, "a gone segment is fetched once");
        assert_eq!(errors, 0, "a gone segment is not a fetch error");
        // The fetches ahead of the cursor find the rest of the deleted 10 s
        // gone too; each is counted once.
        assert!((1..=10).contains(&gone), "gone segments counted: {}", gone);
        assert_eq!(cursor, Some(110 * S));
    }
}
