//! Offline: the audio transitions and fades of an export's clips.
//!
//! A clip's boundary is known when the clip starts (its length in ticks
//! follows from its cue), and no transition starts before the clip it leaves,
//! so each join is planned at the start of its outgoing clip. The audio of
//! both sides around the boundary is decoded here, from each clip's own
//! source, apart from the lanes: the incoming clip is not shown yet, and the
//! outgoing one is gone when its audio is still heard.

use super::live_transitions::EdgeAudio;
use super::*;
use crate::blocks::builtin::mediaplayer::replay::grid::FrameGrid;
use crate::blocks::builtin::mediaplayer::replay::timeline::{covering_frame_start, Applied};
use crate::blocks::builtin::mediaplayer::replay::transition::{
    heard, media_beyond, samples_of_ms, ClipAudio, Fade, Join, Plan, Side,
};

/// Decoded audio, and the `[start, end)` ranges (source time, ns) that are recorded.
type ReadAudio = (AudioStore, Vec<(i64, i64)>);

/// How much of a source is decoded each side of a boundary: more than a
/// transition reaches (2 s of offset and 2 s of duration).
const EDGE_NS: i64 = 4_500_000_000;
/// How far before that the listing goes, for the segment the decoder's
/// preroll comes from.
pub(super) const PREROLL_LIST_NS: i64 = 10 * S;

/// What an export does to the audio besides playing each clip.
#[derive(Default)]
pub(super) struct Shaper {
    joins: Vec<Join>,
    fade_in: Option<Fade>,
    fade_out: Option<Fade>,
    /// Where the latest transition (or cut, or fade-in) is over: the next
    /// one does not start before.
    done: i64,
}

impl Shaper {
    /// Shape the output samples from `first`; whether any changed.
    pub(super) fn apply(&self, first: i64, buf: &mut [f32]) -> bool {
        let mut changed = false;
        // In order: a later join takes over where it starts.
        for j in &self.joins {
            changed |= j.apply(first, buf);
        }
        for f in self.fade_in.iter().chain(&self.fade_out) {
            changed |= f.apply(first, buf);
        }
        changed
    }
}

/// A source opened to read the audio around a boundary.
pub(super) struct EdgeSource {
    /// Never started or shown: it carries the source's stats (its offset)
    /// and what was already logged about it.
    pub(super) lane: Arc<Lane>,
    pub(super) index: Arc<dyn SourceIndex>,
    pub(super) runtime: tokio::runtime::Runtime,
}

impl EdgeSource {
    pub(super) fn offset_ns(&self) -> i64 {
        self.lane.stats().offset_ns()
    }

    /// Run one request to the source, with a deadline.
    pub(super) fn request<T>(
        &self,
        request: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> Result<T, Option<String>> {
        self.runtime
            .block_on(async { tokio::time::timeout(OFFLINE_FRAME_TIMEOUT, request).await })
            .map_err(|_| {
                Some(format!(
                    "no answer from the source within {:?}",
                    OFFLINE_FRAME_TIMEOUT
                ))
            })?
            .map_err(|e| Some(format!("{:#}", e)))
    }
}

/// The ticks a clip of `len_ns` (source time) lasts at `speed`, from output
/// frame `k`: those on which the cursor is still before the clip's end.
pub(super) fn clip_ticks(len_ns: i64, speed: f64, k: i64, on: u32, od: u32) -> i64 {
    let at = |n: i64| {
        let run = tick_rt(k + n, on, od) - tick_rt(k, on, od);
        (speed * run as f64).round() as i64
    };
    let estimate = len_ns as f64 / speed * on as f64 / (od as f64 * 1e9);
    let mut n = (estimate as i64 - 2).max(0);
    while at(n) < len_ns {
        n += 1;
    }
    n
}

impl ReplayPlayer {
    /// Clip `n` starts on output frame `k` as `applied`: set up its fade-in,
    /// the join to the clip after it, or its fade-out.
    pub(super) fn plan_clip_audio(
        &self,
        shaper: &mut Shaper,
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
        let start = audio::sample_of(tick_rt(k, on, od));
        let end = audio::sample_of(tick_rt(k + ticks, on, od));
        shaper.joins.retain(|j| j.until() > start);
        if n == 0 && item.fade_in_ms > 0 {
            let over = (start + samples_of_ms(item.fade_in_ms)).min(end);
            shaper.fade_in = Some(Fade {
                start,
                end: over,
                rising: true,
            });
            shaper.done = over;
        }
        let not_before = shaper.done.max(start);
        let Some(next) = self.clips.get(n + 1) else {
            if item.fade_out_ms > 0 {
                // What runs up to the end still leaves the 5 ms fade, so
                // that the export ends in silence.
                let earliest = not_before.min(end - audio::FADE as i64);
                shaper.fade_out = Some(Fade {
                    start: (end - samples_of_ms(item.fade_out_ms)).max(earliest),
                    end,
                    rising: false,
                });
            }
            return Ok(());
        };
        // No transition, and nothing running past the boundary: the player's
        // own cut.
        if next.transition.is_none() && not_before <= end {
            shaper.done = end + audio::FADE as i64;
            return Ok(());
        }
        let next_speed = next.clip.speed;
        let (outgoing, out_media) = if heard(applied.speed) {
            self.edge_audio(item, true, |source| {
                let first = audio::sample_of(applied.tai - source.offset_ns());
                Ok(first + (end - start))
            })
            .map_err(|e| e.map(|e| format!("clip {}: audio: {}", n, e)))?
        } else {
            (None, 0)
        };
        let (incoming, in_media) = if heard(next_speed) {
            self.edge_audio(next, false, |source| {
                Self::in_sample(source, &next.clip, (on, od))
            })
            .map_err(|e| e.map(|e| format!("clip {}: audio: {}", n + 1, e)))?
        } else {
            (None, 0)
        };
        let plan = Plan::new(
            next.transition.as_ref(),
            end,
            Side {
                speed: applied.speed,
                media: out_media,
            },
            Side {
                speed: next_speed,
                media: in_media,
            },
            not_before,
        );
        debug!(
            "Replay {}: transition into clip {}: boundary at sample {}, {:?}",
            self.block_id,
            n + 1,
            end,
            plan
        );
        shaper.done = plan.end();
        shaper
            .joins
            .push(Join::new(plan, end, not_before, outgoing, incoming));
        Ok(())
    }

    /// The source sample an incoming clip starts at, as its cue will.
    fn in_sample(
        source: &EdgeSource,
        clip: &Clip,
        rate: (u32, u32),
    ) -> Result<i64, Option<String>> {
        Self::in_source_ns(source, clip, rate).map(audio::sample_of)
    }

    /// The source time an incoming clip starts at, as its cue will.
    pub(super) fn in_source_ns(
        source: &EdgeSource,
        clip: &Clip,
        (on, od): (u32, u32),
    ) -> Result<i64, Option<String>> {
        let mut t = in_point_tai(clip).ok_or_else(|| Some("no in point".to_string()))?;
        let first = source
            .request(source.index.first())?
            .ok_or_else(|| Some("the source has no media".to_string()))?;
        let offset = source.offset_ns();
        if clip.in_point.utc.is_some() {
            if let Some(grid) = FrameGrid::new(on, od, first.start_ns + offset) {
                t = covering_frame_start(&grid, t);
            }
        }
        Ok((t - offset).max(first.start_ns))
    }

    /// The audio of `item`'s source around the sample `at` gives, and the
    /// media there is after it (`after`) or before it. A source with no
    /// audio in the clip's tracks is silent: no audio, and no limit.
    fn edge_audio(
        &self,
        item: &ExportClip,
        after: bool,
        at: impl FnOnce(&EdgeSource) -> Result<i64, Option<String>>,
    ) -> Result<(Option<ClipAudio>, i64), Option<String>> {
        let Some((base, open)) = &self.clip_open else {
            return Ok((None, i64::MAX));
        };
        let uri = item.source.as_deref().unwrap_or(base);
        let source = self.edge_source(open.as_ref(), uri)?;
        let at = at(&source)?;
        let at_ns = audio::ns_of(at);
        let (store, recorded) = self.read_audio(&source, at_ns - EDGE_NS, at_ns + EDGE_NS)?;
        let mask = audio::TrackMask::of(item.audio_tracks.as_deref());
        Ok(match media_beyond(&store, mask, &recorded, at, after) {
            Some(media) => (
                Some(ClipAudio {
                    store: Arc::new(store),
                    mask,
                    at_boundary: at,
                }),
                media,
            ),
            None => (None, i64::MAX),
        })
    }

    /// Open `uri` to read the audio around a boundary of it.
    pub(super) fn edge_source(
        &self,
        open: &OpenSource,
        uri: &str,
    ) -> Result<EdgeSource, Option<String>> {
        let opened = open(uri).map_err(Some)?;
        let index = Arc::clone(&opened.index);
        Ok(EdgeSource {
            lane: self.new_lane(opened, None, 0, false),
            index,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| Some(format!("no runtime: {}", e)))?,
        })
    }

    /// The audio of source `uri` around group time `tai`, for a transition of
    /// playback.
    pub(super) fn read_edge(
        &self,
        open: &OpenSource,
        uri: &str,
        tai: i64,
    ) -> Result<EdgeAudio, Option<String>> {
        let source = self.edge_source(open, uri)?;
        let offset_ns = source.offset_ns();
        let at_ns = tai.saturating_sub(offset_ns);
        let (store, recorded) = self.read_audio(&source, at_ns - EDGE_NS, at_ns + EDGE_NS)?;
        Ok(EdgeAudio {
            store: Arc::new(store),
            recorded,
            offset_ns,
        })
    }

    /// Decode the audio of the segments in `[lo, hi)` (source time), and say
    /// which samples are recorded.
    fn read_audio(
        &self,
        source: &EdgeSource,
        lo: i64,
        hi: i64,
    ) -> Result<ReadAudio, Option<String>> {
        // As the preroll of a lane's decode: a segment that ends where the
        // next one starts.
        const SEAM_NS: i64 = 100_000_000;
        let info = source.request(source.index.info())?;
        let segs = source.request(source.index.list(lo - PREROLL_LIST_NS, hi))?;
        let container = info.container.as_deref();
        let mut store = AudioStore::default();
        let mut recorded = Vec::new();
        // The segment before the one at hand, and what its preroll comes from.
        let mut last: Option<(i64, Preroll)> = None;
        for (i, seg) in segs.iter().enumerate() {
            if !self.alive() {
                return Err(None);
            }
            let sample = audio::sample_of;
            recorded.push((sample(seg.start_ns), sample(seg.end_ns)));
            if seg.end_ns <= lo || seg.start_ns >= hi {
                continue;
            }
            let bytes = Arc::new(source.request(source.index.fetch(seg))?);
            let previous = i
                .checked_sub(1)
                .and_then(|p| segs.get(p))
                .filter(|p| (p.end_ns - seg.start_ns).abs() <= SEAM_NS);
            let preroll = match previous {
                Some(p) => match &last {
                    Some((start, kept)) if *start == p.start_ns => Some(kept.clone()),
                    _ => Some(Preroll::Object(Arc::new(
                        source.request(source.index.fetch(p))?,
                    ))),
                },
                None => None,
            };
            // The audio is placed from the picture's first PTS, as when the
            // whole segment is decoded: both from one demux pass, the picture
            // alone when that fails.
            let timeout = decode_timeout(seg.duration_ns());
            let caps = gst::Caps::new_any();
            let both = demux_av(
                Arc::clone(&bytes),
                container,
                &caps,
                timeout,
                &self.threads,
                info.audio_ids.clone(),
            );
            let (origin, demuxed) = match both {
                Ok((video, audio)) => (Ok(video.first_pts), Some(audio)),
                Err(_) => (
                    demux_bytes(Arc::clone(&bytes), container, &caps, timeout, &self.threads)
                        .map(|d| d.first_pts),
                    None,
                ),
            };
            let kept = match &demuxed {
                Some(a) => Preroll::Tail(preroll_tail(&a.tracks)),
                None => Preroll::Object(Arc::clone(&bytes)),
            };
            last = Some((seg.start_ns, kept));
            let origin = match origin {
                Ok(Some(o)) => o,
                Ok(None) => continue,
                Err(e) => {
                    warn!(
                        "Replay {}: segment {} has no audio for a transition: {}",
                        self.block_id, seg.object_id, e
                    );
                    continue;
                }
            };
            let clips = self.decode_audio_clips(
                &source.lane,
                seg,
                bytes,
                container,
                info.audio_ids.as_ref(),
                origin,
                demuxed,
                preroll,
            );
            store.replace_seg(seg.start_ns, clips);
        }
        Ok((store, recorded))
    }
}
