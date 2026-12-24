//! Playback: the audio transitions between queued clips, and the fade-in and
//! fade-out of a cue, on the tick thread.
//!
//! The levels are those of an export: the same [`Plan`] and [`Join`]. A join
//! carries the audio of both clips, read from their sources ahead of the
//! boundary on a thread of its own, so it does not depend on which source the
//! player shows. [`LiveShaper`] plans a join before its clip ends, and checks
//! on every tick that play still is on the line it was planned for; when it is
//! not (pause, seek, cue, speed, the queued clip removed), what was being
//! heard crosses over to what is heard now with the player's short fade.

use super::{lock, ReplayPlayer};
use crate::blocks::builtin::mediaplayer::replay::audio::{
    self, AudioStore, Limiter, TrackMask, CHANNELS, FADE,
};
use crate::blocks::builtin::mediaplayer::replay::timeline::{AudioLine, EndAction, QueueItem};
use crate::blocks::builtin::mediaplayer::replay::transition::{
    heard, media_beyond, samples_of_ms, ClipAudio, Fade, Join, Plan, Side,
};
use std::sync::{Arc, Mutex};
use tracing::warn;

/// How far play may be from the line a transition was planned on.
const LINE_TOLERANCE_NS: i64 = 5_000_000;
/// Time allowed to read the audio, ahead of the earliest sample a transition
/// can change.
const READ_LEAD: i64 = 2 * audio::RATE;

/// The audio of one source around a boundary.
#[derive(Clone)]
pub(super) struct EdgeAudio {
    pub store: Arc<AudioStore>,
    /// The recorded `[start, end)` ranges, in samples.
    pub recorded: Vec<(i64, i64)>,
    /// The source's offset: group time minus this is its own time.
    pub offset_ns: i64,
}

/// The group as this tick's audio sees it.
pub(super) struct Tick {
    /// The tick's running time.
    pub rt: i64,
    /// Ticks per second, `num / den`.
    pub rate: (u32, u32),
    /// The group's time at `rt`.
    pub tai: i64,
    pub speed: f64,
    /// The queued clip playing (0: none).
    pub seq: u64,
    /// The tracks heard now.
    pub tracks: TrackMask,
    /// The group's `audio` choice, for a clip without tracks of its own.
    pub group_tracks: TrackMask,
    /// The audio switch is on and no switch of source is under way.
    pub on: bool,
    pub line: AudioLine,
}

/// Which audio a transition needs: the outgoing clip's end and the incoming
/// clip's start.
#[derive(Clone)]
pub(super) struct Need {
    /// Group time of the outgoing clip's out.
    pub out_tai: i64,
    /// The clip queued next.
    pub next: Arc<QueueItem>,
}

impl Need {
    pub(super) fn same(&self, other: &Self) -> bool {
        self.out_tai == other.out_tai && same_clip(&self.next, &other.next)
    }
}

/// Whether `b` in place of `a` leaves a transition as it is.
fn same_clip(a: &QueueItem, b: &QueueItem) -> bool {
    let uri = |i: &QueueItem| i.source.as_ref().map(|(k, s)| (k.clone(), s.uri.clone()));
    a.start == b.start
        && a.end == b.end
        && a.speed == b.speed
        && a.tracks == b.tracks
        && a.transition == b.transition
        && uri(a) == uri(b)
}

/// One stretch of the line: the clip, and where it is at the boundary.
#[derive(Clone, Copy)]
struct On {
    seq: u64,
    speed: f64,
    /// Group time at the boundary tick.
    tai: i64,
    tracks: TrackMask,
}

struct Planned {
    join: Join,
    /// The boundary: its sample and the running time of its tick.
    boundary: i64,
    boundary_rt: i64,
    /// The running time at which the outgoing clip reaches its out.
    ends_at: i64,
    next: Arc<QueueItem>,
    out: On,
    into: On,
}

struct Faded {
    fade: Fade,
    /// Fade-in: the clip's in, and the running time it is heard from.
    anchor: (i64, i64),
}

impl Faded {
    /// The fade's gain at sample `s`.
    fn gain(&self, s: i64) -> f32 {
        let len = (self.fade.end - self.fade.start).max(1) as f32;
        let done = if self.fade.rising {
            s - self.fade.start
        } else {
            self.fade.end - 1 - s
        };
        (done as f32 / len).clamp(0.0, 1.0)
    }
}

/// What ends on this tick.
#[derive(Default)]
struct Cut {
    joins: Vec<Join>,
    /// The gain the interrupted fades had.
    gain: Option<f32>,
    /// A fade-out is over: whether something plays on after it.
    faded_out: Option<bool>,
}

/// The audio transitions and fades of playback.
#[derive(Default)]
pub(super) struct LiveShaper {
    joins: Vec<Planned>,
    fade_in: Option<Faded>,
    fade_out: Option<Faded>,
    cut: Cut,
    /// Where the latest transition or fade-in is over.
    done: i64,
    /// The track pads have no limiter of their own: one each, used in a mix.
    limiters: [Limiter; audio::MAX_TRACKS],
}

/// The running time of the first tick at or after `rt`.
fn tick_at(rt: i64, (num, den): (u32, u32)) -> i64 {
    let tick = |k: i64| (k as i128 * 1_000_000_000 * den as i128 / num.max(1) as i128) as i64;
    let mut k = (rt as i128 * num as i128 / (1_000_000_000 * den.max(1) as i128)) as i64;
    while tick(k) < rt {
        k += 1;
    }
    tick(k)
}

fn moved(ns: i64, speed: f64) -> i64 {
    (ns as f64 * speed).round() as i64
}

impl LiveShaper {
    /// Take this tick: end what play has left, and start the fades of the cue.
    pub(super) fn tick(&mut self, t: &Tick) {
        self.cut = Cut::default();
        let now = audio::sample_of(t.rt);
        self.joins.retain(|p| p.join.until() > now);
        let mut i = 0;
        while i < self.joins.len() {
            if Self::holds(&mut self.joins[i], t, now) {
                i += 1;
            } else {
                let p = self.joins.remove(i);
                self.cut.joins.push(p.join);
                self.done = now + FADE as i64;
            }
        }
        self.tick_fade_in(t, now);
        self.tick_fade_out(t, now);
    }

    /// Whether play is still on the line `p` was planned for.
    fn holds(p: &mut Planned, t: &Tick, now: i64) -> bool {
        // Past the boundary `p.join` may be over the clip after the incoming
        // one, whose own join takes over.
        let before = now < p.boundary;
        let on = if before { p.out } else { p.into };
        let expected = on.tai + moved(t.rt - p.boundary_rt, on.speed);
        let tracks = if before {
            t.tracks == on.tracks
        } else {
            // A clip queued after this one changes nothing here.
            t.tracks == on.tracks || t.seq != on.seq
        };
        if !t.on || !tracks {
            return false;
        }
        if !before && t.seq != on.seq {
            // A later queued clip has started: it was planned on the line.
            return t.seq > on.seq && t.speed != 0.0;
        }
        if t.speed != on.speed || t.seq != on.seq || (t.tai - expected).abs() > LINE_TOLERANCE_NS {
            return false;
        }
        if before {
            let same_end = t
                .line
                .ends_at
                .is_some_and(|e| (e - p.ends_at).abs() <= LINE_TOLERANCE_NS);
            let Some(next) = t.line.next.as_ref().filter(|n| same_clip(n, &p.next)) else {
                return false;
            };
            if !same_end {
                return false;
            }
            // Replaced by the same clip: it is the one to come.
            p.into.seq = next.seq;
            p.next = Arc::clone(next);
        }
        true
    }

    fn tick_fade_in(&mut self, t: &Tick, now: i64) {
        let playing = t.on && heard(t.speed);
        if let Some(f) = &self.fade_in {
            let (start_tai, start_rt) = f.anchor;
            let on_line = playing
                && t.line.region.is_some_and(|r| r.start == start_tai)
                && (t.tai - (start_tai + (t.rt - start_rt))).abs() <= LINE_TOLERANCE_NS;
            if now >= f.fade.end {
                self.fade_in = None;
            } else if !on_line {
                self.cut.gain = Some(f.gain(now));
                self.fade_in = None;
                self.done = now + FADE as i64;
            }
        }
        let Some(r) = t.line.region.filter(|r| r.fade_in_ms > 0) else {
            return;
        };
        let period = 1_000_000_000 * t.rate.1 as i64 / t.rate.0.max(1) as i64;
        let into = t.tai - r.start;
        if self.fade_in.is_none() && playing && (0..2 * period).contains(&into) {
            let start = now - (audio::sample_of(t.tai) - audio::sample_of(r.start));
            let fade = Fade {
                start,
                end: start + samples_of_ms(r.fade_in_ms),
                rising: true,
            };
            self.done = self.done.max(fade.end);
            self.fade_in = Some(Faded {
                fade,
                anchor: (r.start, t.rt - into),
            });
        }
    }

    fn tick_fade_out(&mut self, t: &Tick, now: i64) {
        // The fade this line asks for.
        let wanted = t
            .line
            .region
            .filter(|r| r.fade_out_ms > 0 && r.end_action != EndAction::Loop)
            .filter(|_| t.on && heard(t.speed) && t.line.next.is_none())
            .zip(t.line.ends_at)
            .map(|(r, at)| (audio::sample_of(tick_at(at, t.rate)), r.fade_out_ms));
        if let Some(f) = &self.fade_out {
            if now >= f.fade.end {
                self.cut.faded_out = Some(t.on && heard(t.speed));
                self.fade_out = None;
            } else if wanted.is_some_and(|(e, _)| (e - f.fade.end).abs() < FADE as i64) {
                return;
            } else {
                self.cut.gain = Some(f.gain(now));
                self.fade_out = None;
            }
        }
        let Some((end, ms)) = wanted.filter(|(end, _)| *end > now) else {
            return;
        };
        // From where it is when it comes late, so that it does not jump.
        let start = (end - samples_of_ms(ms))
            .max(self.done.min(end - FADE as i64))
            .max(now);
        self.fade_out = Some(Faded {
            fade: Fade {
                start,
                end,
                rising: false,
            },
            anchor: (0, 0),
        });
    }

    /// The audio to read now for the transition into the clip queued next.
    pub(super) fn need(&self, t: &Tick) -> Option<Need> {
        let next = t.line.next.as_ref()?;
        let region = t.line.region?;
        let at = t.line.ends_at?;
        let spec = next.transition.as_ref();
        if !t.on || t.speed <= 0.0 || self.joins.iter().any(|p| p.into.seq == next.seq) {
            return None;
        }
        let boundary = audio::sample_of(tick_at(at, t.rate));
        // No transition, and nothing running past the boundary: the player's
        // own cut.
        if spec.is_none() && self.done <= boundary {
            return None;
        }
        if !heard(t.speed) && !heard(next.speed) {
            return None;
        }
        let early = spec.map_or(0, |s| {
            samples_of_ms(s.duration_ms) + samples_of_ms((-s.offset_ms).max(0))
        });
        (boundary - audio::sample_of(t.rt) <= early + READ_LEAD).then(|| Need {
            out_tai: region.end,
            next: Arc::clone(next),
        })
    }

    /// Plan the join of `need` with the audio read for it: `outgoing` and
    /// `incoming` are `None` for a source that could not be read. Call with
    /// the tick `need` came from.
    pub(super) fn plan(
        &mut self,
        t: &Tick,
        outgoing: Option<&EdgeAudio>,
        incoming: Option<&EdgeAudio>,
    ) {
        let (Some(next), Some(ends_at)) = (&t.line.next, t.line.ends_at) else {
            return;
        };
        let boundary_rt = tick_at(ends_at, t.rate);
        let boundary = audio::sample_of(boundary_rt);
        let now = audio::sample_of(t.rt);
        if boundary <= now {
            return;
        }
        let into_tracks = next.tracks.unwrap_or(t.group_tracks);
        let out = On {
            seq: t.seq,
            speed: t.speed,
            tai: t.tai + moved(boundary_rt - t.rt, t.speed),
            tracks: t.tracks,
        };
        let into = On {
            seq: next.seq,
            speed: next.speed,
            tai: next.start + moved(boundary_rt - ends_at, next.speed),
            tracks: into_tracks,
        };
        let side = |edge: Option<&EdgeAudio>, on: On, after: bool| {
            let none = (None, i64::MAX);
            let Some(e) = edge.filter(|_| heard(on.speed)) else {
                return none;
            };
            let at = audio::sample_of(on.tai - e.offset_ns);
            match media_beyond(&e.store, on.tracks, &e.recorded, at, after) {
                Some(media) => (
                    Some(ClipAudio {
                        store: Arc::clone(&e.store),
                        mask: on.tracks,
                        at_boundary: at,
                    }),
                    media,
                ),
                None => none,
            }
        };
        let (old, old_media) = side(outgoing, out, true);
        let (new, new_media) = side(incoming, into, false);
        let not_before = self.done.max(now);
        let plan = Plan::new(
            next.transition.as_ref(),
            boundary,
            Side {
                speed: out.speed,
                media: old_media,
            },
            Side {
                speed: into.speed,
                media: new_media,
            },
            not_before,
        );
        self.done = plan.end();
        self.joins.push(Planned {
            join: Join::new(plan, boundary, not_before, old, new),
            boundary,
            boundary_rt,
            ends_at,
            next: Arc::clone(next),
            out,
            into,
        });
    }

    /// Shape `audio_out`'s samples from `first`; whether any changed. The
    /// output's own limiter keeps a mix within full scale.
    pub(super) fn apply(&self, first: i64, buf: &mut [f32]) -> bool {
        self.shape(None, first, buf).0
    }

    /// Shape track `k`'s pad: the same, and within full scale while mixing.
    pub(super) fn apply_track(&mut self, k: usize, first: i64, buf: &mut [f32]) -> bool {
        let (changed, mixed) = self.shape(Some(k), first, buf);
        if let Some(l) = self.limiters.get_mut(k) {
            if mixed || l.is_limiting() {
                l.process(buf);
            }
        }
        changed
    }

    /// Whether anything changed, and whether a join made any of it.
    fn shape(&self, track: Option<usize>, first: i64, buf: &mut [f32]) -> (bool, bool) {
        let of = |j: &Join, buf: &mut [f32]| match track {
            Some(k) => j.only(k).apply(first, buf),
            None => j.apply(first, buf),
        };
        let mut mixed = false;
        for p in &self.joins {
            mixed |= of(&p.join, buf);
        }
        let mut changed = mixed;
        for f in self.fade_in.iter().chain(&self.fade_out) {
            for (i, frame) in buf.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
                let s = first + i as i64;
                // A rising fade is silent before it starts, a falling one
                // after its end.
                let g = f.gain(s);
                if g < 1.0 {
                    frame.iter_mut().for_each(|v| *v *= g);
                    changed = true;
                }
            }
        }
        match self.cut.faded_out {
            // Frozen at the out: not even the tail of what would go on.
            Some(false) => {
                buf.fill(0.0);
                changed = true;
            }
            // Something plays on: it fades in.
            Some(true) => {
                for (i, frame) in buf
                    .as_chunks_mut::<CHANNELS>()
                    .0
                    .iter_mut()
                    .take(FADE)
                    .enumerate()
                {
                    let r = (i + 1) as f32 / FADE as f32;
                    frame.iter_mut().for_each(|v| *v *= r);
                }
                changed = true;
            }
            None => {}
        }
        // What was interrupted crosses over to what is heard now.
        if !self.cut.joins.is_empty() {
            let mut old = buf.to_vec();
            for j in &self.cut.joins {
                mixed |= of(j, &mut old);
            }
            let frames = buf.as_chunks_mut::<CHANNELS>().0;
            let was = old.as_chunks::<CHANNELS>().0;
            for (i, (frame, was)) in frames.iter_mut().zip(was).take(FADE).enumerate() {
                let r = (i + 1) as f32 / FADE as f32;
                for (v, w) in frame.iter_mut().zip(was) {
                    *v = *w * (1.0 - r) + *v * r;
                }
            }
            changed = true;
        }
        if let Some(g) = self.cut.gain {
            for (i, frame) in buf.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
                let r = ((i + 1) as f32 / FADE as f32).min(1.0);
                frame.iter_mut().for_each(|v| *v *= g + (1.0 - g) * r);
            }
            changed = true;
        }
        (changed, mixed)
    }
}

/// What was read for a [`Need`]: the outgoing and the incoming source's
/// audio.
struct Loaded {
    need: Need,
    out_uri: String,
    audio: Option<(EdgeAudio, EdgeAudio)>,
}

/// The shaper of a playing player, and the reading of the audio it needs.
#[derive(Default)]
pub(super) struct LiveTransitions {
    pub(super) shaper: LiveShaper,
    /// What is being read, or was last.
    asked: Option<(Need, String)>,
    loaded: Arc<Mutex<Option<Loaded>>>,
}

impl LiveTransitions {
    /// Take this tick: see [`LiveShaper::tick`], and plan the transition
    /// into the clip queued next once its audio is read. Never blocks: the
    /// reading is on a thread of its own.
    pub(super) fn tick(&mut self, player: &Arc<ReplayPlayer>, t: &Tick) {
        self.shaper.tick(t);
        let Some(need) = self.shaper.need(t) else {
            return;
        };
        // The source of the clip playing: the one shown.
        let Some(out_uri) = player.current().uri.clone() else {
            return;
        };
        if !self
            .asked
            .as_ref()
            .is_some_and(|(n, u)| n.same(&need) && *u == out_uri)
        {
            self.asked = Some((need.clone(), out_uri.clone()));
            self.read(player, need.clone(), out_uri.clone());
        }
        let loaded = lock(&self.loaded);
        if let Some(Loaded {
            audio: Some((outgoing, incoming)),
            ..
        }) = loaded
            .as_ref()
            .filter(|l| l.need.same(&need) && l.out_uri == out_uri)
        {
            self.shaper.plan(t, Some(outgoing), Some(incoming));
        }
    }

    fn read(&self, player: &Arc<ReplayPlayer>, need: Need, out_uri: String) {
        let Some(open) = player.switching.clone() else {
            return;
        };
        let player = Arc::clone(player);
        let slot = Arc::clone(&self.loaded);
        let spawned = std::thread::Builder::new()
            .name("replay-transition".into())
            .spawn(move || {
                let in_uri = need
                    .next
                    .source_for(&player.block_id)
                    .map_or(out_uri.as_str(), |s| s.uri.as_str());
                let read = |uri: &str, tai: i64| player.read_edge(open.as_ref(), uri, tai);
                let audio = read(&out_uri, need.out_tai)
                    .and_then(|o| read(in_uri, need.next.start).map(|i| (o, i)));
                let audio = match audio {
                    Ok(a) => Some(a),
                    // `None`: the player is stopping.
                    Err(e) => {
                        if let Some(e) = e {
                            warn!(
                                "Replay {}: no audio for the transition, it is a cut: {}",
                                player.block_id, e
                            );
                        }
                        None
                    }
                };
                *lock(&slot) = Some(Loaded {
                    need,
                    out_uri,
                    audio,
                });
            });
        if let Err(e) = spawned {
            warn!("Replay: no thread to read a transition's audio: {}", e);
        }
    }
}

#[cfg(test)]
mod tests;
