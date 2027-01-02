//! Offline: the video transitions and fades of an export's clips.
//!
//! As with the audio ([`super::transitions`]), each join is planned at the
//! start of its outgoing clip. The pictures the transition needs that the
//! export does not show by itself (the incoming clip's before its In, the
//! outgoing one's after its Out) are decoded then, from each clip's own
//! source and into the memory the player chose. The export then replaces the
//! picture of each frame in a transition with the blend. No frame is added or
//! removed, so the timing is as without.
//!
//! Where the two clips differ in picture size only, the output stays in the
//! outgoing clip's layout for the whole transition and the incoming pictures
//! are fitted into it, so the size changes once, on the first frame after the
//! transition. Playback does the same ([`super::live_video`]).

use super::transitions::{clip_ticks, EdgeSource, PREROLL_LIST_NS};
use super::*;
use crate::blocks::builtin::mediaplayer::replay::decode::SLOW_DECODER_STEP;
use crate::blocks::builtin::mediaplayer::replay::grid::FrameGrid;
use crate::blocks::builtin::mediaplayer::replay::timeline::Applied;
use crate::blocks::builtin::mediaplayer::replay::transition::recorded_beyond;
use crate::blocks::builtin::mediaplayer::replay::video_blend;
use crate::blocks::builtin::mediaplayer::replay::video_gl::{GlBlender, GlFitter};
use crate::blocks::builtin::mediaplayer::replay::video_transition::{
    frames_of_ms, rgb, Composite, Room, VideoFade, Window,
};
use std::collections::BTreeSet;
use strom_types::replay::ReplayVideoTransitionType;

/// What an export does to the pictures besides showing each clip.
#[derive(Default)]
pub(super) struct VideoShaper {
    joins: Vec<VideoJoin>,
    fade_in: Option<VideoFade>,
    fade_out: Option<VideoFade>,
    /// The first output frame free of the latest transition or fade-in.
    done: i64,
    /// Made on the first blend of pictures in device memory.
    gl: Option<GlBlender>,
    /// Made on the first picture in device memory to be fitted.
    fitter: Option<GlFitter>,
}

/// One transition: its window and, per output frame, the picture of the clip
/// the export does not show on that frame.
struct VideoJoin {
    window: Window,
    /// Counts the pictures of `other` in the decoded budget.
    _accounts: [Option<Arc<Account>>; 2],
    /// Per output frame, the picture and the caps it decoded to.
    other: HashMap<i64, (gst::Buffer, gst::Caps)>,
    /// The outgoing clip's layout on the first frame of the window, which the
    /// output keeps for the whole window.
    held: gst::Caps,
}

/// The decoded pictures of a source around an instant.
#[derive(Clone)]
pub(super) struct Pictures {
    /// By source time, ns.
    pub(super) frames: BTreeMap<i64, gst::Buffer>,
    /// The recorded ranges, in audio samples of source time.
    pub(super) recorded: Vec<(i64, i64)>,
    /// The caps each segment decoded to, by the source time of its first
    /// picture: a source may change layout from one segment to the next.
    pub(super) layouts: BTreeMap<i64, gst::Caps>,
    /// What was kept of the read, held while the pictures are.
    pub(super) account: Option<Arc<Account>>,
}

/// What one read for a transition cost. Its bytes are taken out of the
/// player's decoded budget until it is dropped.
pub(super) struct Account {
    /// Pictures decoded.
    pub(super) decoded: usize,
    /// Pictures kept of them.
    pub(super) kept: usize,
    /// Bytes of the pictures kept.
    pub(super) bytes: u64,
    /// Decoders opened.
    pub(super) decoders: u32,
    /// The player's bytes held for transitions.
    pub(super) held: Arc<AtomicU64>,
}

impl Drop for Account {
    fn drop(&mut self) {
        self.held.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// How often a read waiting for room in the decoded budget looks again.
const ROOM_POLL: Duration = Duration::from_millis(5);

/// How long the read for one transition has waited for room in the decoded
/// budget.
#[derive(Default)]
pub(super) struct BudgetWait {
    /// The waits that are over, when the one under way began, and how many
    /// sides of the read are in it.
    state: Mutex<(Duration, Option<Instant>, u32)>,
}

impl BudgetWait {
    /// Start waiting; `first` runs when no side was waiting already, before
    /// the wait shows in [`Self::total`].
    pub(super) fn begin(&self, first: impl FnOnce()) {
        let mut state = lock(&self.state);
        if state.2 == 0 {
            first();
            state.1 = Some(Instant::now());
        }
        state.2 += 1;
    }

    fn end(&self) {
        let mut state = lock(&self.state);
        state.2 = state.2.saturating_sub(1);
        if state.2 == 0 {
            if let Some(since) = state.1.take() {
                state.0 += since.elapsed();
            }
        }
    }

    /// Count `earlier`, what the reads before this one waited.
    pub(super) fn add(&self, earlier: Duration) {
        lock(&self.state).0 += earlier;
    }

    /// All the waits, the one under way included.
    pub(super) fn total(&self) -> Duration {
        let state = lock(&self.state);
        state.0 + state.1.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

/// Where [`ReplayPlayer::read_pictures`] has got to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reading {
    /// The index is read.
    Listed,
    /// Fetching a segment.
    Fetch,
    /// Decoding it.
    Decode,
    /// Done with it.
    Between,
}

/// What the two sides of one transition's read share while they run at once
/// (#2107).
#[derive(Default)]
pub(super) struct BothSides {
    /// What each side, outgoing then incoming, last got room for and does not
    /// yet count in `transition_bytes`.
    claims: Mutex<[u64; 2]>,
    /// A side ended without its pictures: the other has nothing left to do.
    failed: AtomicBool,
}

impl BothSides {
    /// Side `side` (0 or 1), whose claim ends when this is dropped: after its
    /// pictures are counted in `transition_bytes`.
    pub(super) fn side(&self, side: usize) -> ReadSide<'_> {
        ReadSide { both: self, side }
    }

    pub(super) fn fail(&self) {
        self.failed.store(true, Ordering::Relaxed);
    }
}

pub(super) struct ReadSide<'a> {
    both: &'a BothSides,
    side: usize,
}

impl Drop for ReadSide<'_> {
    fn drop(&mut self) {
        lock(&self.both.claims)[self.side] = 0;
    }
}

/// Keep of `frames` only those [`Pictures::at`] gives for one of `times`.
/// Applied again with more frames, it gives what it would for all of them at
/// once.
fn keep_shown(frames: &mut BTreeMap<i64, gst::Buffer>, times: &[i64]) {
    let shown: BTreeSet<i64> = times
        .iter()
        .filter_map(|t| {
            frames
                .range(..=*t)
                .next_back()
                .or_else(|| frames.iter().next())
                .map(|(k, _)| *k)
        })
        .collect();
    frames.retain(|k, _| shown.contains(k));
}

impl Pictures {
    /// The picture at `t`: the last that has started, else the first.
    pub(super) fn at(&self, t: i64) -> Option<gst::Buffer> {
        self.frames
            .range(..=t)
            .next_back()
            .or_else(|| self.frames.iter().next())
            .map(|(_, b)| b.clone())
    }

    /// The caps of the picture [`Self::at`] gives for `t`.
    pub(super) fn caps_at(&self, t: i64) -> Option<gst::Caps> {
        self.layouts
            .range(..=t)
            .next_back()
            .or_else(|| self.layouts.iter().next())
            .map(|(_, c)| c.clone())
    }

    /// The whole output frames of `step_ns` of source time there are media
    /// for, after `at` (`after`) or before it.
    pub(super) fn media_frames(&self, at: i64, after: bool, step_ns: f64) -> i64 {
        let samples = recorded_beyond(&self.recorded, audio::sample_of(at), after);
        (audio::ns_of(samples) as f64 / step_ns).floor() as i64
    }
}

impl VideoShaper {
    /// The layout the output is held in on frame `k`, when that frame is in
    /// a transition.
    pub(super) fn layout(&self, k: i64) -> Option<&gst::Caps> {
        self.joins
            .iter()
            .find(|j| j.window.composite(k).is_some())
            .map(|j| &j.held)
    }

    /// The picture of output frame `k`, in `caps`, of which `shown` (in
    /// `shown_caps`) is what the clip playing has.
    pub(super) fn apply(
        &mut self,
        player: &ReplayPlayer,
        k: i64,
        shown: &gst::Buffer,
        shown_caps: &gst::Caps,
        caps: &gst::Caps,
    ) -> Result<gst::Buffer, Option<String>> {
        let join = self.joins.iter().find(|j| j.window.composite(k).is_some());
        let mut op = join.and_then(|j| j.window.composite(k)).unwrap_or_default();
        // The list's own fade goes on top of a transition's.
        op.tints[1] = self
            .fade_out
            .and_then(|f| f.tint(k))
            .or_else(|| self.fade_in.and_then(|f| f.tint(k)));
        if op == Composite::default() && same_layout(shown_caps, caps) {
            return Ok(shown.clone());
        }
        let shown = fit_picture(&mut self.fitter, player, shown_caps, caps, shown).map_err(Some)?;
        let incoming_shown = join.is_some_and(|j| k >= j.window.boundary);
        let other = match join.and_then(|j| j.other.get(&k)) {
            Some((b, from)) => {
                Some(fit_picture(&mut self.fitter, player, from, caps, b).map_err(Some)?)
            }
            None => None,
        };
        if op == Composite::default() {
            return Ok(shown);
        }
        let (mut first, mut second) = (shown.clone(), shown);
        if let Some(other) = other {
            if op.blend.is_some() {
                if incoming_shown {
                    first = other;
                } else {
                    second = other;
                }
            } else {
                first = other.clone();
                second = other;
            }
        }
        blend_pictures(&mut self.gl, player, caps, &first, &second, &op).map_err(Some)
    }
}

/// The memory pictures in `caps` are in.
pub(super) fn caps_memory(caps: &gst::Caps) -> FrameMemory {
    let feature = |name: &str| caps.features(0).is_some_and(|f| f.contains(name));
    [FrameMemory::Cuda, FrameMemory::Gl]
        .into_iter()
        .find(|m| m.feature().is_some_and(feature))
        .unwrap_or(FrameMemory::System)
}

/// Whether pictures in `a` and in `b`, of two layouts, differ in a way that
/// fitting one into the other covers: in size, not in memory or format, and
/// neither is interlaced (scaling would mix the fields).
fn fittable(a: &gst::Caps, b: &gst::Caps) -> bool {
    let progressive_nv12 = |caps: &gst::Caps| {
        gst_video::VideoInfo::from_caps(caps).is_ok_and(|i| {
            i.format() == gst_video::VideoFormat::Nv12
                && i.interlace_mode() == gst_video::VideoInterlaceMode::Progressive
        })
    };
    caps_memory(a) == caps_memory(b) && progressive_nv12(a) && progressive_nv12(b)
}

/// Whether pictures in `caps` can be shown in the layout `held`: as they are,
/// or fitted into it.
pub(super) fn fits_into(held: &gst::Caps, caps: &gst::Caps) -> bool {
    same_layout(held, caps) || fittable(held, caps)
}

/// `picture`, in `from`, as a picture in the layout of `to`: itself when it
/// is in that layout, else scaled into it with its proportions kept and black
/// borders, on the CPU for system memory, else in GL with the fitter `gl`
/// (made on first use).
pub(super) fn fit_picture(
    gl: &mut Option<GlFitter>,
    player: &ReplayPlayer,
    from: &gst::Caps,
    to: &gst::Caps,
    picture: &gst::Buffer,
) -> Result<gst::Buffer, String> {
    if same_layout(from, to) {
        return Ok(picture.clone());
    }
    if !fittable(from, to) {
        return Err(format!(
            "video transition: cannot fit {} into {}",
            layout_name(from),
            layout_name(to)
        ));
    }
    let memory = caps_memory(to);
    if memory == FrameMemory::System {
        let info = |caps: &gst::Caps| {
            gst_video::VideoInfo::from_caps(caps).map_err(|e| format!("video transition: {}", e))
        };
        return video_blend::fit(picture, &info(from)?, &info(to)?);
    }
    ready_fitter(gl, player, from, to)?;
    match gl.as_mut() {
        Some(gl) => gl.fit(picture),
        None => Err("no GL fitter".to_string()),
    }
}

/// Make the GL fitter [`fit_picture`] needs from `from` to `to`, if it needs
/// one and `gl` is not it.
pub(super) fn ready_fitter(
    gl: &mut Option<GlFitter>,
    player: &ReplayPlayer,
    from: &gst::Caps,
    to: &gst::Caps,
) -> Result<(), String> {
    let memory = caps_memory(to);
    if same_layout(from, to)
        || !fittable(from, to)
        || memory == FrameMemory::System
        || gl.as_ref().is_some_and(|g| g.takes(from, to))
    {
        return Ok(());
    }
    let anchor = player
        .appsrc
        .upgrade()
        .ok_or_else(|| "the output is gone".to_string())?;
    let mut fitter = GlFitter::new(from, to, memory, Some(anchor.upcast_ref()), &player.threads)?;
    fitter.list_in(&player.holding.gl);
    *gl = Some(fitter);
    Ok(())
}

/// The same for the blender of [`blend_pictures`] in `caps`.
pub(super) fn ready_blender(
    gl: &mut Option<GlBlender>,
    player: &ReplayPlayer,
    caps: &gst::Caps,
) -> Result<(), String> {
    let memory = caps_memory(caps);
    if memory == FrameMemory::System || gl.as_ref().is_some_and(|g| g.takes(caps)) {
        return Ok(());
    }
    let anchor = player
        .appsrc
        .upgrade()
        .ok_or_else(|| "the output is gone".to_string())?;
    let mut blender = GlBlender::new(caps, memory, Some(anchor.upcast_ref()), &player.threads)?;
    blender.list_in(&player.holding.gl);
    *gl = Some(blender);
    Ok(())
}

/// The picture `op` makes of `first` and `second`, both in `caps`: on the CPU
/// for system memory, else in GL, with the blender `gl` (made on first use).
pub(super) fn blend_pictures(
    gl: &mut Option<GlBlender>,
    player: &ReplayPlayer,
    caps: &gst::Caps,
    first: &gst::Buffer,
    second: &gst::Buffer,
    op: &Composite,
) -> Result<gst::Buffer, String> {
    let memory = caps_memory(caps);
    if memory == FrameMemory::System {
        let info = gst_video::VideoInfo::from_caps(caps)
            .map_err(|e| format!("video transition: {}", e))?;
        return video_blend::blend(first, second, &info, op);
    }
    ready_blender(gl, player, caps)?;
    match gl.as_mut() {
        Some(gl) => gl.blend(first, second, op),
        None => Err("no GL blender".to_string()),
    }
}

impl ReplayPlayer {
    /// Clip `n` starts on output frame `k` as `applied`: set up its fade-in,
    /// the transition to the clip after it, or its fade-out.
    pub(super) fn plan_clip_video(
        &self,
        shaper: &mut VideoShaper,
        n: usize,
        applied: &Applied,
        k: i64,
        (on, od): (u32, u32),
    ) -> Result<(), Option<String>> {
        let item = &self.clips[n];
        let (Some(region), Some(bounds)) = (applied.region, self.timeline.bounds()) else {
            return Ok(());
        };
        let clip_end = region.end.min(bounds.end).max(region.start + 1);
        let ticks = clip_ticks(clip_end - applied.tai, applied.speed, k, on, od);
        let end = k + ticks;
        shaper.joins.retain(|j| j.window.end > k);
        if let Some(f) = item.video.fade_in.as_ref().filter(|_| n == 0) {
            let over = k + frames_of_ms(f.duration_ms, on, od).min(ticks);
            shaper.fade_in = Some(VideoFade {
                start: k,
                end: over,
                rising: true,
                color: rgb(f.color.as_deref()),
            });
            shaper.done = over;
        }
        let Some(next) = self.clips.get(n + 1) else {
            shaper.fade_out = item.video.fade_out.as_ref().map(|f| {
                let len = frames_of_ms(f.duration_ms, on, od).min(ticks);
                // It waits for a fade-in or transition still running, and
                // still ends the export on its colour.
                let start = if len > 0 {
                    (end - len).max(shaper.done.max(k).min(end - 1))
                } else {
                    end
                };
                VideoFade {
                    start,
                    end,
                    rising: false,
                    color: rgb(f.color.as_deref()),
                }
            });
            return Ok(());
        };
        let Some(spec) = &next.video.transition else {
            return Ok(());
        };
        let len = frames_of_ms(spec.duration_ms, on, od);
        if len < 1 || spec.kind == ReplayVideoTransitionType::Cut {
            return Ok(());
        }
        let Some((base, open)) = &self.clip_open else {
            return Ok(());
        };
        let open_side = |side: &ExportClip| {
            self.edge_source(open.as_ref(), side.source.as_deref().unwrap_or(base))
        };
        let fail = |n: usize| move |e: String| format!("clip {}: video: {}", n, e);
        let period_ns = od as f64 * 1e9 / on as f64;
        let (out_step, in_step) = (period_ns * applied.speed, period_ns * next.clip.speed);
        // One frame more than a transition can reach, each way.
        let reach = |step: f64| (step * (len + 1) as f64).ceil() as i64;

        let outgoing = open_side(item)?;
        let out_offset = outgoing.offset_ns();
        let out_at = clip_end - out_offset;
        // The source time each clip shows on output frame `f` where the
        // other one plays: only those pictures are kept.
        let out_time = |f: i64| {
            let run = tick_rt(f, on, od) - tick_rt(k, on, od);
            applied.tai + (applied.speed * run as f64).round() as i64 - out_offset
        };
        let out_times: Vec<i64> = (end..=end + len).map(out_time).collect();
        let after = self
            .read_pictures(
                &outgoing,
                out_at - reach(out_step),
                out_at + reach(out_step),
                &out_times,
                (on, od),
                &|_| {},
                // An export holds both sides until the join is over: waiting
                // for room there could wait for itself.
                &|_| Ok(()),
            )
            .map_err(|e| e.map(fail(n)))?;
        let incoming = open_side(next)?;
        let in_at = Self::in_source_ns(&incoming, &next.clip, (on, od))?;
        let in_time = |f: i64| {
            let run = tick_rt(end, on, od) - tick_rt(f, on, od);
            in_at - (next.clip.speed * run as f64).round() as i64
        };
        let mut in_times: Vec<i64> = ((end - len - 1).max(k)..end).map(in_time).collect();
        in_times.push(in_at);
        let before = self
            .read_pictures(
                &incoming,
                in_at - reach(in_step),
                in_at + reach(in_step),
                &in_times,
                (on, od),
                &|_| {},
                // An export holds both sides until the join is over: waiting
                // for room there could wait for itself.
                &|_| Ok(()),
            )
            .map_err(|e| e.map(fail(n + 1)))?;
        let next_len = match (in_point_tai(&next.clip), out_point_tai(&next.clip)) {
            (Some(a), Some(b)) => clip_ticks((b - a).max(1), next.clip.speed, end, on, od),
            _ => return Ok(()),
        };
        let room = Room {
            in_media: before.media_frames(in_at, false, in_step),
            out_media: after.media_frames(out_at, true, out_step),
            not_before: shaper.done.max(k),
            next_end: end + next_len,
        };
        let Some(window) = Window::new(spec, end, room, (on, od)) else {
            return Ok(());
        };
        // The output keeps the layout the outgoing clip has on the first
        // frame of the transition. Pictures that differ from it in more than
        // their size are not blended: a cut.
        let run = tick_rt(end, on, od) - tick_rt(window.start, on, od);
        let back = ((applied.speed * run as f64).round() as i64).max(1);
        let (Some(held), Some(incoming_caps)) =
            (after.caps_at(out_at - back), before.caps_at(in_at))
        else {
            return Ok(());
        };
        if !fits_into(&held, &incoming_caps) {
            return Ok(());
        }
        let mut other = HashMap::new();
        for f in window.start..window.end {
            let Some(op) = window.composite(f) else {
                continue;
            };
            let incoming_shown = f >= end;
            if op.blend.is_none() && op.incoming == incoming_shown {
                continue;
            }
            let (pictures, at) = if incoming_shown {
                // The outgoing clip goes on past its Out, on the cursor it
                // had.
                (&after, out_time(f))
            } else {
                (&before, in_time(f))
            };
            let (Some(picture), Some(caps)) = (pictures.at(at), pictures.caps_at(at)) else {
                return Ok(());
            };
            if !fits_into(&held, &caps) {
                return Ok(());
            }
            other.insert(f, (picture, caps));
        }
        debug!(
            "Replay {}: video transition into clip {}: boundary at frame {}, {:?}",
            self.block_id,
            n + 1,
            end,
            window
        );
        let side = |p: &Pictures| {
            p.account
                .as_deref()
                .map_or((0, 0, 0, 0), |a| (a.kept, a.decoded, a.bytes, a.decoders))
        };
        let (out, into) = (side(&after), side(&before));
        info!(
            "Replay {}: pictures for the transition into clip {}: outgoing {} kept of {} \
             ({} bytes), incoming {} kept of {} ({} bytes), {} decoder(s) opened",
            self.block_id,
            n + 1,
            out.0,
            out.1,
            out.2,
            into.0,
            into.1,
            into.2,
            out.3 + into.3
        );
        shaper.done = window.end;
        shaper.joins.push(VideoJoin {
            window,
            _accounts: [after.account.clone(), before.account.clone()],
            other,
            held,
        });
        Ok(())
    }

    /// Decode the pictures of the segments of `source` in `[lo, hi)` (source
    /// time) and keep those shown at `times`. A segment that does not decode
    /// counts as not recorded. `at` is told where the read has got to: the
    /// index read, and each segment's fetch and decode.
    /// `room` is asked before each segment is decoded, with the bytes the
    /// read will hold once it is; its error ends the read.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn read_pictures(
        &self,
        source: &EdgeSource,
        lo: i64,
        hi: i64,
        times: &[i64],
        rate: (u32, u32),
        at: &dyn Fn(Reading),
        room: &dyn Fn(u64) -> Result<(), Option<String>>,
    ) -> Result<Pictures, Option<String>> {
        let info = source.request(source.index.info())?;
        // Listed from well before `lo`, for the segment that holds it.
        let segs = source.request(source.index.list(lo - PREROLL_LIST_NS, hi))?;
        at(Reading::Listed);
        let container = info.container.as_deref();
        // Before the decoder, so that it is counted until that is gone.
        let _open = OpenDecoder::new(&self.holding.read_decoders);
        let anchor = self.appsrc.upgrade().map(|a| a.upcast::<gst::Element>());
        let mut decoder =
            SegmentDecoder::with_memory(self.decoder, self.frame_memory(), anchor.as_ref())
                .with_threads(self.threads.clone())
                .with_cuda_count(self.holding.cuda_contexts.clone());
        let mut pictures = Pictures {
            frames: BTreeMap::new(),
            recorded: Vec::new(),
            layouts: BTreeMap::new(),
            account: None,
        };
        let mut decoded_frames = 0;
        for seg in segs.iter().filter(|s| s.end_ns > lo && s.start_ns < hi) {
            if !self.alive() {
                return Err(None);
            }
            // What is kept so far, and the pictures `times` take of this
            // segment, at the size of the largest seen.
            let kept: u64 = pictures.frames.values().map(|b| b.size() as u64).sum();
            let each = pictures
                .frames
                .values()
                .map(|b| b.size() as u64)
                .max()
                .unwrap_or_else(|| self.picture_size());
            let shown = times
                .iter()
                .filter(|t| (seg.start_ns..seg.end_ns).contains(*t))
                .count()
                .max(1) as u64;
            room(kept.saturating_add(each.max(1).saturating_mul(shown)))?;
            at(Reading::Fetch);
            let bytes = Arc::new(source.request(source.index.fetch(seg))?);
            let timeout = decode_timeout(seg.duration_ns());
            at(Reading::Decode);
            let decoded = decoder.decode(bytes, container, timeout);
            at(Reading::Between);
            let decoded = match decoded {
                Ok(d) => d,
                Err(e) => {
                    warn!(
                        "Replay {}: segment {} has no picture for a transition: {}",
                        self.block_id, seg.object_id, e
                    );
                    continue;
                }
            };
            let (n, d) = caps_frame_rate(&decoded.caps).unwrap_or(rate);
            let Some(grid) = FrameGrid::new(n, d, seg.first_sample_tai()) else {
                continue;
            };
            let frames = map_to_grid(seg, &grid, decoded.frames, decoded.first_pts);
            if let Some((first, _)) = frames.first() {
                pictures.layouts.insert(*first, decoded.caps);
            }
            decoded_frames += frames.len();
            pictures.frames.extend(frames);
            // Segment by segment, so that no more than one is held whole.
            keep_shown(&mut pictures.frames, times);
            pictures
                .recorded
                .push((audio::sample_of(seg.start_ns), audio::sample_of(seg.end_ns)));
        }
        let started = Instant::now();
        drop(decoder);
        let took = started.elapsed();
        if took >= SLOW_DECODER_STEP {
            info!(
                "Replay {}: tearing down a transition's decoder took {} ms",
                self.block_id,
                took.as_millis()
            );
        }
        #[cfg(test)]
        super::slow_release::apply(&self.block_id, pictures.frames.values_mut());
        let bytes: u64 = pictures.frames.values().map(|b| b.size() as u64).sum();
        self.transition_bytes.fetch_add(bytes, Ordering::Relaxed);
        pictures.account = Some(Arc::new(Account {
            decoded: decoded_frames,
            kept: pictures.frames.len(),
            bytes,
            decoders: u32::from(decoded_frames > 0),
            held: Arc::clone(&self.transition_bytes),
        }));
        Ok(pictures)
    }

    /// The bytes of one picture in the output's layout; 0 before there is one.
    fn picture_size(&self) -> u64 {
        lock(&self.caps)
            .as_ref()
            .and_then(|c| gstreamer_video::VideoInfo::from_caps(c).ok())
            .map_or(0, |i| i.size() as u64)
    }

    /// Wait until `bytes` fit in the decoded budget beside what transitions
    /// and an old lane hold, and what the other side of this read has asked
    /// for. `Err(None)` when the request is given up or the other side fails,
    /// also with room to spare, so that a read nobody waits for fetches and
    /// decodes no further segment; or when the player stops during a wait.
    pub(super) fn wait_for_room(
        &self,
        side: &ReadSide,
        bytes: u64,
        given_up: &AtomicBool,
        waited: &BudgetWait,
    ) -> Result<(), Option<String>> {
        // Checked and claimed under one lock, so that the two sides cannot
        // both take the same room.
        let room = || {
            let mut claims = lock(&side.both.claims);
            let held = self.transition_bytes.load(Ordering::Relaxed);
            let fits = held
                .saturating_add(claims[1 - side.side])
                .saturating_add(bytes)
                <= self.default_decoded_budget;
            if fits {
                claims[side.side] = bytes;
            }
            fits
        };
        let other_failed = || side.both.failed.load(Ordering::Relaxed);
        if given_up.load(Ordering::Relaxed) || other_failed() {
            return Err(None);
        }
        if room() {
            return Ok(());
        }
        // One wait of the read, also when both its sides wait.
        waited.begin(|| {
            self.holding.budget_waits.fetch_add(1, Ordering::Relaxed);
            #[cfg(test)]
            super::slow_release::note_wait(&self.block_id);
        });
        info!(
            "Replay {}: a transition's read waits for room in the decoded budget: \
             {} bytes more, {} of {} held",
            self.block_id,
            bytes,
            self.transition_bytes.load(Ordering::Relaxed),
            self.decoded_budget()
        );
        let answer = loop {
            if given_up.load(Ordering::Relaxed) || !self.alive() || other_failed() {
                break Err(None);
            }
            if room() {
                break Ok(());
            }
            std::thread::sleep(ROOM_POLL);
        };
        waited.end();
        answer
    }
}

fn out_point_tai(clip: &Clip) -> Option<i64> {
    let at = &clip.out;
    match (&at.t, &at.utc) {
        (Some(t), _) => t.trim().parse().ok(),
        (None, Some(u)) => strom_types::tai::parse_utc(u).map(strom_types::tai::utc_to_tai_ns),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::blocks::builtin::mediaplayer::replay::decode::PipelineThreads;
    use crate::blocks::builtin::mediaplayer::replay::source::{self, SourceSpec};
    use crate::blocks::builtin::mediaplayer::replay::timeline::get_or_create;
    use crate::client_auth::AuthMethod;

    const BASE: i64 = 1_800_000_000_000_000_000;

    /// `count` 1 s segments of 100 fps H.264 with B-frames in `root/fast`,
    /// from [`BASE`].
    pub(in super::super) fn write_fast_source(root: &std::path::Path, count: i64) {
        let p = gst::parse::launch(
            "videotestsrc num-buffers=100 ! video/x-raw,width=320,height=240,framerate=100/1 ! \
             x264enc bframes=2 key-int-max=100 ! h264parse ! mpegtsmux ! \
             appsink name=sink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = p
            .by_name("sink")
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        p.set_state(gst::State::Playing).unwrap();
        let mut ts = Vec::new();
        while let Ok(s) = sink.pull_sample() {
            ts.extend_from_slice(&s.buffer().unwrap().map_readable().unwrap());
        }
        p.set_state(gst::State::Null).unwrap();
        let dir = root.join("fast");
        std::fs::create_dir_all(&dir).unwrap();
        let mut segments = Vec::new();
        for i in 0..count {
            let name = format!("seg_{}.ts", i);
            std::fs::write(dir.join(&name), &ts).unwrap();
            segments.push(serde_json::json!({
                "object": name,
                "start_ns": BASE + i * S,
                "end_ns": BASE + (i + 1) * S,
            }));
        }
        let index = serde_json::json!({
            "container": "video/mp2t",
            "codec": "video/h264",
            "frame_rate": {"numerator": 100, "denominator": 1},
            "absolute_time": false,
            "segments": segments,
        });
        std::fs::write(dir.join("index.json"), index.to_string()).unwrap();
    }

    /// A transition of 10 frames at 25 fps from a 100 fps source keeps the
    /// pictures those frames show, not the three between each two, and their
    /// bytes come out of the decoded budget while they are held (#1879).
    #[test]
    fn a_transition_keeps_the_pictures_the_output_shows() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_fast_source(root.path(), 2);
        let index = source::open(
            &SourceSpec::Local(root.path().join("fast")),
            AuthMethod::None,
            root.path(),
        )
        .unwrap();
        let appsrc = gst::ElementFactory::make("appsrc")
            .build()
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let player = ReplayPlayer::new(
            "a",
            Arc::clone(&index),
            get_or_create(uuid::Uuid::new_v4(), "g"),
            &appsrc,
            2,
            4,
            Output::default(),
            PipelineThreads::Outside,
        );
        let open: Arc<OpenSource> = Arc::new(move |uri: &str| -> Result<OpenedSource, String> {
            Ok(OpenedSource {
                index: Arc::clone(&index),
                uri: uri.to_string(),
                ident: Default::default(),
                media: Default::default(),
            })
        });
        let edge = player.edge_source(open.as_ref(), "fast").unwrap();

        // The 10 frames and one more, 5 ms into a source frame each.
        let step = S / 25;
        let at = BASE + 800_000_000 + 5_000_000;
        let times: Vec<i64> = (0..11).map(|n| at + n * step).collect();
        let whole = player.lane_budget(1);
        let pictures = player
            .read_pictures(
                &edge,
                at - 11 * step,
                at + 11 * step,
                &times,
                (25, 1),
                &|_| {},
                &|_| Ok(()),
            )
            .unwrap();

        assert_eq!(pictures.frames.len(), times.len(), "pictures kept");
        for t in &times {
            let (shown, _) = pictures.frames.range(..=*t).next_back().expect("a picture");
            assert!(t - shown < S / 100, "at {t}: the picture of {shown}");
        }
        let bytes: u64 = pictures.frames.values().map(|b| b.size() as u64).sum();
        assert!(bytes > 0);
        assert_eq!(player.lane_budget(1), whole - bytes);
        drop(pictures);
        assert_eq!(player.lane_budget(1), whole);
    }

    /// Only a difference in size is fitted: other memory, another format or
    /// interlaced pictures stay a cut.
    #[test]
    fn only_a_difference_in_size_is_fitted() {
        gst::init().unwrap();
        let caps = |width: i32, format: &str, mode: &str| {
            gst::Caps::builder("video/x-raw")
                .field("format", format)
                .field("width", width)
                .field("height", 240i32)
                .field("framerate", gst::Fraction::new(25, 1))
                .field("interlace-mode", mode)
                .build()
        };
        let small = caps(320, "NV12", "progressive");
        assert!(fittable(&small, &caps(640, "NV12", "progressive")));
        assert!(!fittable(&small, &caps(640, "I420", "progressive")));
        assert!(!fittable(&small, &caps(640, "NV12", "interleaved")));
        let mut cuda = caps(640, "NV12", "progressive");
        cuda.make_mut()
            .set_features_simple(Some(gst::CapsFeatures::new(["memory:CUDAMemory"])));
        assert!(!fittable(&small, &cuda));
    }

    /// A read for a transition decodes nothing while its pictures would not
    /// fit the decoded budget, and goes on once there is room (#2096). The
    /// budget bounds the transitions' pictures; a clip change still hands an
    /// old lane's store over the top of it, and the lanes keep their floor.
    #[test]
    fn a_transition_read_waits_for_room_in_the_budget() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_fast_source(root.path(), 2);
        let index = source::open(
            &SourceSpec::Local(root.path().join("fast")),
            AuthMethod::None,
            root.path(),
        )
        .unwrap();
        let appsrc = gst::ElementFactory::make("appsrc")
            .build()
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let player = ReplayPlayer::new(
            "room",
            Arc::clone(&index),
            get_or_create(uuid::Uuid::new_v4(), "g"),
            &appsrc,
            2,
            4,
            Output::default(),
            PipelineThreads::Outside,
        );
        let open: Arc<OpenSource> = Arc::new(move |uri: &str| -> Result<OpenedSource, String> {
            Ok(OpenedSource {
                index: Arc::clone(&index),
                uri: uri.to_string(),
                ident: Default::default(),
                media: Default::default(),
            })
        });
        let edge = player.edge_source(open.as_ref(), "fast").unwrap();
        let step = S / 25;
        let at = BASE + 800_000_000;
        let times: Vec<i64> = (0..11).map(|n| at + n * step).collect();
        let budget = player.decoded_budget();
        // All of it held but one byte, as by a transition before.
        let held = crate::blocks::builtin::mediaplayer::replay::player::release::Counted::new(
            &player.transition_bytes,
            budget - 1,
        );
        let given_up = AtomicBool::new(false);
        let waited = BudgetWait::default();
        let both = BothSides::default();
        let claim = both.side(0);
        std::thread::scope(|scope| {
            let read = scope.spawn(|| {
                player.read_pictures(
                    &edge,
                    at - 11 * step,
                    at + 11 * step,
                    &times,
                    (25, 1),
                    &|_| {},
                    &|bytes| player.wait_for_room(&claim, bytes, &given_up, &waited),
                )
            });
            let started = Instant::now();
            while waited.total().is_zero() && started.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(ROOM_POLL);
            }
            std::thread::sleep(Duration::from_millis(200));
            let (waiting, finished) = (waited.total(), read.is_finished());
            let during = player.transition_bytes.load(Ordering::Relaxed);
            drop(held);
            let freed = Instant::now();
            while !read.is_finished() {
                if freed.elapsed() >= Duration::from_secs(10) {
                    // So that the thread ends and the scope can join it.
                    given_up.store(true, Ordering::Relaxed);
                    panic!("the read did not finish within 10 s of there being room");
                }
                std::thread::sleep(ROOM_POLL);
            }
            let pictures = read.join().unwrap().unwrap();
            assert!(!finished, "read with no room");
            assert!(!waiting.is_zero(), "did not wait");
            assert_eq!(during, budget - 1);
            assert!(!pictures.frames.is_empty());
            assert!(player.transition_bytes.load(Ordering::Relaxed) <= budget);
        });
        assert_eq!(player.holding.budget_waits.load(Ordering::Relaxed), 1);
    }

    /// Two sides of one read decode at once, with room for one of them: one
    /// waits, and what is held never passes the budget (#2107).
    #[test]
    fn two_sides_read_at_once_do_not_pass_the_budget_together() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_fast_source(root.path(), 2);
        let index = source::open(
            &SourceSpec::Local(root.path().join("fast")),
            AuthMethod::None,
            root.path(),
        )
        .unwrap();
        let appsrc = gst::ElementFactory::make("appsrc")
            .build()
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let player = ReplayPlayer::new(
            "sides",
            Arc::clone(&index),
            get_or_create(uuid::Uuid::new_v4(), "g"),
            &appsrc,
            2,
            4,
            Output::default(),
            PipelineThreads::Outside,
        );
        let open: Arc<OpenSource> = Arc::new(move |uri: &str| -> Result<OpenedSource, String> {
            Ok(OpenedSource {
                index: Arc::clone(&index),
                uri: uri.to_string(),
                ident: Default::default(),
                media: Default::default(),
            })
        });
        // Five pictures in the first segment and six in the second.
        let step = S / 25;
        let at = BASE + 800_000_000;
        let times: Vec<i64> = (0..11).map(|n| at + n * step).collect();
        let read = |room: &dyn Fn(u64) -> Result<(), Option<String>>| {
            let edge = player.edge_source(open.as_ref(), "fast").unwrap();
            player.read_pictures(
                &edge,
                at - 11 * step,
                at + 11 * step,
                &times,
                (25, 1),
                &|_| {},
                room,
            )
        };
        let one = read(&|_| Ok(())).unwrap();
        let side_bytes = player.transition_bytes.load(Ordering::Relaxed);
        assert!(side_bytes > 0);
        drop(one);

        let budget = player.decoded_budget();
        // Room for one side and half of another.
        let held = crate::blocks::builtin::mediaplayer::replay::player::release::Counted::new(
            &player.transition_bytes,
            budget - side_bytes - side_bytes / 2,
        );
        let both = BothSides::default();
        let given_up = AtomicBool::new(false);
        let waited = BudgetWait::default();
        let at_second = std::sync::atomic::AtomicUsize::new(0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for side in 0..2 {
                let tx = tx.clone();
                let (read, player, both, given_up, waited, at_second) =
                    (&read, &player, &both, &given_up, &waited, &at_second);
                scope.spawn(move || {
                    let claim = both.side(side);
                    let asks = std::cell::Cell::new(0);
                    let answer = read(&|bytes| {
                        asks.set(asks.get() + 1);
                        // Both ask for their second segment before either
                        // has decoded it.
                        if asks.get() == 2 {
                            at_second.fetch_add(1, Ordering::SeqCst);
                            let started = Instant::now();
                            while at_second.load(Ordering::SeqCst) < 2
                                && started.elapsed() < Duration::from_secs(10)
                            {
                                std::thread::yield_now();
                            }
                        }
                        player.wait_for_room(&claim, bytes, given_up, waited)
                    });
                    drop(claim);
                    let _ = tx.send(answer);
                });
            }
            let first = rx.recv_timeout(Duration::from_secs(30));
            // Long enough for the other side to finish, had it not waited.
            std::thread::sleep(Duration::from_millis(500));
            let during = player.transition_bytes.load(Ordering::Relaxed);
            let waiting = !waited.total().is_zero();
            let early = rx.try_recv().is_ok();
            let first = first.map(|answer| answer.map(drop));
            let second = rx.recv_timeout(Duration::from_secs(10));
            // So that the scope can join whatever is still waiting.
            given_up.store(true, Ordering::Relaxed);
            assert!(during <= budget, "{during} held of {budget}");
            assert!(waiting && !early, "the other side did not wait");
            assert!(matches!(first, Ok(Ok(()))), "the first side failed");
            assert!(matches!(second, Ok(Ok(_))), "the second side did not end");
            assert!(player.transition_bytes.load(Ordering::Relaxed) <= budget);
        });
        assert_eq!(player.holding.budget_waits.load(Ordering::Relaxed), 1);
        drop(held);
    }

    /// A read given up while it decodes a segment fetches none after it, also
    /// with room for them all (#2107).
    #[test]
    fn a_read_given_up_fetches_no_further_segment() {
        gst::init().unwrap();
        let root = tempfile::tempdir().unwrap();
        write_fast_source(root.path(), 2);
        let index = source::open(
            &SourceSpec::Local(root.path().join("fast")),
            AuthMethod::None,
            root.path(),
        )
        .unwrap();
        let appsrc = gst::ElementFactory::make("appsrc")
            .build()
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        let player = ReplayPlayer::new(
            "abandoned",
            Arc::clone(&index),
            get_or_create(uuid::Uuid::new_v4(), "g"),
            &appsrc,
            2,
            4,
            Output::default(),
            PipelineThreads::Outside,
        );
        let open: Arc<OpenSource> = Arc::new(move |uri: &str| -> Result<OpenedSource, String> {
            Ok(OpenedSource {
                index: Arc::clone(&index),
                uri: uri.to_string(),
                ident: Default::default(),
                media: Default::default(),
            })
        });
        let edge = player.edge_source(open.as_ref(), "fast").unwrap();
        // Pictures from both segments.
        let step = S / 25;
        let at = BASE + 800_000_000;
        let times: Vec<i64> = (0..11).map(|n| at + n * step).collect();
        let given_up = AtomicBool::new(false);
        let waited = BudgetWait::default();
        let both = BothSides::default();
        let claim = both.side(0);
        let fetches = std::cell::Cell::new(0);
        let answer = player.read_pictures(
            &edge,
            at - 11 * step,
            at + 11 * step,
            &times,
            (25, 1),
            &|reading| match reading {
                Reading::Fetch => fetches.set(fetches.get() + 1),
                Reading::Decode => given_up.store(true, Ordering::Relaxed),
                _ => {}
            },
            &|bytes| player.wait_for_room(&claim, bytes, &given_up, &waited),
        );
        assert_eq!(fetches.get(), 1, "segments fetched");
        assert!(matches!(answer, Err(None)), "the read went on");
        assert_eq!(player.transition_bytes.load(Ordering::Relaxed), 0);
    }
}
