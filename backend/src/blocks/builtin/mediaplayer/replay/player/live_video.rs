//! Playback: the video transitions between queued clips, and the video
//! fade-in and fade-out of a cue, on the tick thread.
//!
//! The model and the blend are those of an export ([`super::video`]): the same
//! [`Window`], with the boundary at frame 0, and the same pictures. The frame
//! of a tick follows from the cursor, not from a count of ticks, so a pause
//! holds the picture and play goes on from it.
//!
//! The pictures the player does not show by itself (the incoming clip's before
//! its In, the outgoing one's after its Out) are decoded ahead of the boundary
//! on a thread of its own, where the GL blender and fitter are also made for
//! pictures in device memory. A transition is shortened when they come late, and is a cut
//! when they do not come at all.
//!
//! Where the two clips differ in picture size only, the output stays in the
//! outgoing clip's layout for the whole transition and the incoming pictures
//! are fitted into it, as in an export.

use super::release::Retired;
use super::tick_times::PictureTimes;
use super::transitions::clip_ticks;
use super::video::{
    blend_pictures, caps_memory, fit_picture, fits_into, ready_blender, ready_fitter, BothSides,
    BudgetWait, Pictures, Reading,
};
use super::*;
use crate::blocks::builtin::mediaplayer::replay::timeline::{AudioLine, EndAction, QueueItem};
use crate::blocks::builtin::mediaplayer::replay::video_gl::{GlBlender, GlFitter};
use crate::blocks::builtin::mediaplayer::replay::video_transition::{
    frames_of_ms, Blend, Composite, Room, VideoFade, Window,
};
use std::sync::atomic::AtomicUsize;
use strom_types::replay::ReplayVideoTransitionType;

mod why;
use why::End;

/// How far the cursor may be from where play would have taken it.
const TOLERANCE_NS: f64 = 5_000_000.0;
/// How long before the earliest frame a transition can change its pictures
/// are read.
const READ_LEAD_S: i64 = 3;
/// The time between two reads of a recording that is still short.
const RETRY_NS: i64 = 250_000_000;
/// A lookup is made this much late, so that rounding does not move it to the
/// picture before one that starts on its time.
const SLACK_NS: i64 = 1_000;
/// What the pictures of one transition or fade cost the tick thread.
#[derive(Default)]
struct Cost {
    ticks: u32,
    /// Ticks that took longer than one output period.
    over_period: u32,
    total: Duration,
    max: Duration,
    fit_max: Duration,
    blend_max: Duration,
    tally: Tally,
}

/// The frames of transitions taken, each counted once.
#[derive(Default)]
struct Tally {
    /// The length of the windows that were drawn.
    planned: i64,
    drawn: u32,
    /// Of `drawn`, those without the other picture they needed.
    without: u32,
}

impl Cost {
    fn tick(&mut self, took: Duration, period: Duration) {
        self.ticks += 1;
        self.over_period += u32::from(took > period);
        self.total += took;
        self.max = self.max.max(took);
    }

    /// Log the totals, if there are any, and start over.
    fn report(&mut self, block_id: &str) {
        let c = std::mem::take(self);
        if c.ticks == 0 && c.tally.drawn == 0 {
            return;
        }
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        info!(
            "Replay {}: video transition or fade rendered on {} ticks: mean {:.1} ms, \
             max {:.1} ms (fit max {:.1} ms, blend max {:.1} ms), {} over one period; \
             transitions drawn on {} of {} planned ticks, {} without the other picture",
            block_id,
            c.ticks,
            ms(c.total) / f64::from(c.ticks.max(1)),
            ms(c.max),
            ms(c.fit_max),
            ms(c.blend_max),
            c.over_period,
            c.tally.drawn,
            c.tally.planned,
            c.tally.without
        );
    }
}

/// The group as this tick's picture sees it.
pub(super) struct VideoTick {
    /// The tick's running time.
    pub rt: i64,
    /// Ticks per second, `num / den`.
    pub rate: (u32, u32),
    /// The group's time at `rt`.
    pub tai: i64,
    pub speed: f64,
    /// The queued clip playing (0: none).
    pub seq: u64,
    /// A switch of source is under way.
    pub switching: bool,
    /// The source shown has the picture of this tick.
    pub has_picture: bool,
    pub line: AudioLine,
}

impl VideoTick {
    fn period_ns(&self) -> f64 {
        self.rate.1 as f64 * 1e9 / self.rate.0.max(1) as f64
    }

    /// The whole output frames play at `speed` takes for `ns` of media.
    fn frames(&self, ns: i64, speed: f64) -> i64 {
        (ns as f64 / (speed * self.period_ns()) + 0.01).floor() as i64
    }

    /// How long after the output frame's time, counted from `ends_at`, its
    /// tick runs: constant while play goes on.
    fn phase(&self, ends_at: i64) -> f64 {
        (self.rt - ends_at) as f64 - self.to_end(ends_at) as f64 * self.period_ns()
    }

    /// The frame of this tick counted from the first tick at or after
    /// `ends_at`: negative before it.
    fn to_end(&self, ends_at: i64) -> i64 {
        -(((ends_at - self.rt) as f64 / self.period_ns() - 0.01).ceil() as i64)
    }

    /// Whether the cursor is where play (or a pause) since `seen`, a running
    /// time and the group's time then, would have it: no seek between.
    fn follows(&self, seen: (i64, i64), speed: f64) -> bool {
        let moved = (self.tai - seen.1) as f64;
        let furthest = speed * (self.rt - seen.0) as f64 + TOLERANCE_NS;
        (-TOLERANCE_NS..=furthest).contains(&moved)
    }

    /// Whether the speed is `speed`, or a pause.
    fn at_speed(&self, speed: f64) -> bool {
        self.speed == 0.0 || (self.speed - speed).abs() < 1e-9
    }

    /// Whether play has reached the boundary into the queued clip `seq`: it
    /// plays, or this tick is at or after the out of the clip before it.
    fn reached(&self, seq: u64) -> bool {
        let next = self.line.next.as_ref();
        self.seq == seq
            || (next.is_some_and(|n| n.seq == seq)
                && self.line.ends_at.is_some_and(|e| self.to_end(e) >= 0))
    }
}

/// Whether `b` in place of `a` leaves a video transition as it is.
fn same_video(a: &QueueItem, b: &QueueItem) -> bool {
    video_changes(a, b).iter().all(|(_, changed)| !changed)
}

/// What of `a` a video transition depends on, and whether `b` has it changed.
fn video_changes(a: &QueueItem, b: &QueueItem) -> [(&'static str, bool); 5] {
    let uri = |i: &QueueItem| i.source.as_ref().map(|(k, s)| (k.clone(), s.uri.clone()));
    [
        ("start", a.start != b.start),
        ("end", a.end != b.end),
        ("speed", a.speed != b.speed),
        ("transition", a.video_transition != b.video_transition),
        ("source", uri(a) != uri(b)),
    ]
}

/// The pictures read of one side of a boundary, and the source time there.
#[derive(Clone)]
pub(super) struct Edge {
    pub pictures: Pictures,
    pub at: i64,
}

/// One planned transition.
struct Join {
    /// Boundary at frame 0.
    window: Window,
    next: Arc<QueueItem>,
    /// The queued clip it leaves (0: a cue).
    from: u64,
    /// The outgoing clip's out, and the source position play reaches it at.
    out_end: i64,
    end_tai: i64,
    out_speed: f64,
    /// Running time from the out being reached to the boundary's tick.
    phase: f64,
    outgoing: Edge,
    incoming: Edge,
    /// The outgoing clip's layout on the first frame of the window, which the
    /// output keeps for the whole window.
    held: gst::Caps,
    /// The frame of the latest tick, and that tick.
    frame: i64,
    seen: (i64, i64),
    /// The incoming clip plays.
    crossed: bool,
    /// The frames of the window drawn, and the latest of them.
    drawn: u32,
    drawn_frame: Option<i64>,
    /// Why it was let go, until that is said.
    ended: Option<End>,
    /// What was queued in its place, when it was let go for that.
    queued_instead: Option<String>,
}

impl Join {
    /// Take this tick; an error when the transition is over, or play left it
    /// (a seek, another cue or speed, the queued clip removed, a source that
    /// has no picture): a cut.
    fn follow(&mut self, t: &VideoTick) -> Result<(), End> {
        if t.switching {
            return Err(End::SwitchWaiting);
        }
        let crossing = !self.crossed && t.seq == self.next.seq;
        self.crossed |= crossing;
        let (seq, speed) = if self.crossed {
            (self.next.seq, self.next.speed)
        } else {
            (self.from, self.out_speed)
        };
        if t.seq != seq {
            return Err(End::Cue);
        }
        if !t.at_speed(speed) {
            return Err(End::Speed);
        }
        if !crossing && !t.follows(self.seen, speed) {
            return Err(End::Seek);
        }
        let Some(region) = t.line.region else {
            return Err(End::Cue);
        };
        if self.crossed {
            if !t.has_picture {
                return Err(End::NoIncomingPicture);
            }
            self.frame = t.frames(t.tai - region.start, speed);
        } else {
            let Some(next) = t.line.next.as_ref().filter(|n| same_video(n, &self.next)) else {
                let queued = t.line.next.as_deref();
                self.queued_instead = Some(why::queued_instead(queued, &self.next, t.seq));
                return Err(End::ClipRemoved);
            };
            // Replaced by the same clip: it is the one to come.
            self.next = Arc::clone(next);
            if region.end != self.out_end {
                return Err(End::OutMoved);
            }
            if t.speed != 0.0 {
                let Some(ends_at) = t.line.ends_at else {
                    return Err(End::OutMoved);
                };
                let end = t.tai as f64 + t.speed * (ends_at - t.rt) as f64;
                if (end - self.end_tai as f64).abs() > TOLERANCE_NS {
                    return Err(End::OutMoved);
                }
                self.frame = t.to_end(ends_at);
            }
        }
        self.seen = (t.rt, t.tai);
        if self.frame < self.window.end {
            Ok(())
        } else {
            Err(End::Over)
        }
    }

    /// The pictures of the clip the player does not show on `frame`, and the
    /// source time of the one it needs there.
    fn other_at(&self, frame: i64, period_ns: f64) -> (&Edge, i64) {
        let from_boundary = frame as f64 * period_ns + self.phase;
        let (edge, speed) = if frame >= 0 {
            (&self.outgoing, self.out_speed)
        } else {
            (&self.incoming, self.next.speed)
        };
        (edge, edge.at + (speed * from_boundary).round() as i64)
    }

    /// The picture of the clip the player does not show on this frame, and
    /// its caps.
    fn other(&self, period_ns: f64) -> Option<(gst::Buffer, gst::Caps)> {
        let (edge, at) = self.other_at(self.frame, period_ns);
        edge.pictures
            .at(at + SLACK_NS)
            .zip(edge.pictures.caps_at(at))
    }

    /// Whether every picture the transition takes can be shown in the layout
    /// held.
    fn fits(&self, period_ns: f64) -> bool {
        let fits = |caps: Option<gst::Caps>| caps.is_some_and(|c| fits_into(&self.held, &c));
        fits(self.incoming.pictures.caps_at(self.incoming.at))
            && (self.window.start..self.window.end)
                .filter(|&f| {
                    self.window
                        .composite(f)
                        .is_some_and(|op| op.blend.is_some() || op.incoming != (f >= 0))
                })
                .all(|f| {
                    let (edge, at) = self.other_at(f, period_ns);
                    fits(edge.pictures.caps_at(at))
                })
    }
}

/// A fade of a cue that has begun.
struct Faded {
    fade: VideoFade,
    /// The clip's in (fade-in) or out (fade-out).
    anchor: i64,
    /// The source position at which play reaches the out (fade-out).
    end_tai: i64,
    speed: f64,
    frame: i64,
    seen: (i64, i64),
}

/// What the picture of one tick is made of.
#[derive(Default)]
pub(super) struct Shape {
    pub op: Composite,
    /// The clip the player does not show, when `op` needs it.
    pub other: Option<gst::Buffer>,
    /// The caps of `other`.
    pub other_caps: Option<gst::Caps>,
    /// The picture shown is the incoming clip's.
    pub incoming_shown: bool,
    /// The layout a transition holds the output in.
    pub held: Option<gst::Caps>,
}

/// Which pictures a transition needs.
#[derive(Clone)]
pub(super) struct Need {
    pub next: Arc<QueueItem>,
    /// The source position of the outgoing clip's out.
    pub end_tai: i64,
    /// The frame of this tick, counted from the boundary.
    pub frame: i64,
    /// The transition's length in output frames.
    pub len: i64,
}

/// The video transitions and fades of playback.
#[derive(Default)]
pub(super) struct LiveShaper {
    joins: Vec<Join>,
    fade_in: Option<Faded>,
    fade_out: Option<Faded>,
    /// A clip (its number and in) and the frames from its in that its fade-in
    /// or the transition into it take.
    done: (u64, i64, i64),
    /// Transitions that have ended, with their pictures: for [`LiveVideo`] to
    /// free off the tick.
    retired: Vec<Join>,
    /// The frames taken since [`LiveVideo`] last added them to its cost.
    tally: Tally,
}

impl LiveShaper {
    /// Take this tick, and say what its picture is made of.
    pub(super) fn tick(&mut self, t: &VideoTick) -> Shape {
        let mut i = 0;
        while i < self.joins.len() {
            let j = &mut self.joins[i];
            match j.follow(t) {
                Ok(()) => {
                    if let Some(r) = t.line.region.filter(|_| j.crossed) {
                        self.done = (j.next.seq, r.start, j.window.end);
                    }
                    i += 1;
                }
                Err(end) => {
                    let mut over = self.joins.remove(i);
                    over.ended = Some(end);
                    self.retired.push(over);
                }
            }
        }
        self.tick_fade_in(t);
        self.tick_fade_out(t);
        let mut shape = Shape::default();
        let join = self
            .joins
            .iter_mut()
            .find_map(|j| j.window.composite(j.frame).map(|op| (j, op)));
        if let Some((j, op)) = join {
            let incoming_shown = j.frame >= 0;
            let need = op.blend.is_some() || op.incoming != incoming_shown;
            let other = need.then(|| j.other(t.period_ns())).flatten();
            // A pause takes the same frame again.
            if j.drawn_frame != Some(j.frame) {
                if j.drawn == 0 {
                    self.tally.planned += j.window.end - j.window.start;
                }
                j.drawn_frame = Some(j.frame);
                j.drawn += 1;
                self.tally.drawn += 1;
                self.tally.without += u32::from(need && other.is_none());
            }
            if !need || other.is_some() {
                let (other, other_caps) = other.unzip();
                shape = Shape {
                    op,
                    other,
                    other_caps,
                    incoming_shown,
                    held: None,
                };
            }
            // Also on a frame with nothing to blend: the size does not change
            // inside a transition.
            shape.held = Some(j.held.clone());
        }
        // The cue's own fade goes on top of a transition's.
        shape.op.tints[1] = [&self.fade_out, &self.fade_in]
            .into_iter()
            .flatten()
            .find_map(|f| f.fade.tint(f.frame));
        shape
    }

    /// The frames from its in that are taken in the clip `seq` from `start`.
    fn taken(&self, seq: u64, start: i64) -> i64 {
        match self.done {
            (s, from, frames) if s == seq && from == start => frames,
            _ => 0,
        }
    }

    fn tick_fade_in(&mut self, t: &VideoTick) {
        let region = t.line.region.filter(|_| !t.switching && t.seq == 0);
        if let Some(f) = &mut self.fade_in {
            let on_line = region.is_some_and(|r| r.start == f.anchor)
                && t.at_speed(f.speed)
                && t.follows(f.seen, f.speed);
            if on_line {
                f.frame = t.frames(t.tai - f.anchor, f.speed);
                f.seen = (t.rt, t.tai);
            }
            if !on_line || f.frame >= f.fade.end {
                self.fade_in = None;
            }
        }
        let Some((r, fade)) = region.and_then(|r| Some((r, r.video_fade_in?))) else {
            return;
        };
        // Only once it plays: a cued clip that waits shows its picture.
        let into = (t.tai - r.start) as f64;
        let starts = t.speed > 0.0 && (0.0..2.0 * t.speed * t.period_ns()).contains(&into);
        if self.fade_in.is_some() || !starts {
            return;
        }
        let (on, od) = t.rate;
        let len = frames_of_ms(fade.duration_ms, on, od).min(clip_ticks(
            r.end - r.start,
            t.speed,
            0,
            on,
            od,
        ));
        let frame = t.frames(t.tai - r.start, t.speed);
        if frame >= len {
            return;
        }
        self.done = (0, r.start, len);
        self.fade_in = Some(Faded {
            fade: VideoFade {
                start: 0,
                end: len,
                rising: true,
                color: fade.color,
            },
            anchor: r.start,
            end_tai: 0,
            speed: t.speed,
            frame,
            seen: (t.rt, t.tai),
        });
    }

    fn tick_fade_out(&mut self, t: &VideoTick) {
        let wanted = t
            .line
            .region
            .filter(|r| r.end_action != EndAction::Loop)
            .filter(|_| !t.switching)
            .and_then(|r| Some((r, r.video_fade_out?)));
        let Some((r, fade)) = wanted else {
            self.fade_out = None;
            return;
        };
        let queued = t.line.next.is_some();
        // A clip queued behind a clip frozen on its colour waits for `play`:
        // the colour stays.
        let at_out = |f: &&mut Faded| f.anchor == r.end && (!queued || t.speed == 0.0);
        if let Some(f) = self.fade_out.as_mut().filter(at_out) {
            // Held at the out: the colour stays.
            if t.tai as f64 >= f.end_tai as f64 - 1.5 * f.speed * t.period_ns() {
                f.frame = f.fade.end - 1;
                f.seen = (t.rt, t.tai);
                return;
            }
        }
        if queued {
            self.fade_out = None;
            return;
        }
        if t.speed == 0.0 {
            // A pause holds the picture.
            let held = self.fade_out.as_ref().is_some_and(|f| {
                f.anchor == r.end && t.follows(f.seen, f.speed) && t.tai >= f.seen.1
            });
            if !held {
                self.fade_out = None;
            }
            return;
        }
        let (Some(ends_at), true) = (t.line.ends_at, t.speed > 0.0) else {
            self.fade_out = None;
            return;
        };
        let (on, od) = t.rate;
        let frame = t.to_end(ends_at);
        let len = frames_of_ms(fade.duration_ms, on, od).min(clip_ticks(
            r.end - r.start,
            t.speed,
            0,
            on,
            od,
        ));
        // It waits for a fade-in or transition still running, and still ends
        // on the colour.
        let done = self.taken(t.seq, r.start);
        let clip_start = frame - t.frames(t.tai - r.start, t.speed);
        let start = if len > 0 {
            (-len).max(clip_start + done).min(-1)
        } else {
            0
        };
        self.fade_out = Some(Faded {
            fade: VideoFade {
                start,
                end: 0,
                rising: false,
                color: fade.color,
            },
            anchor: r.end,
            end_tai: t.tai + (t.speed * (ends_at - t.rt) as f64).round() as i64,
            speed: t.speed,
            frame,
            seen: (t.rt, t.tai),
        });
    }

    /// The pictures to read now for the transition into the clip queued next.
    pub(super) fn need(&self, t: &VideoTick) -> Option<Need> {
        let next = t.line.next.as_ref()?;
        let spec = next.video_transition.as_ref()?;
        let ends_at = t.line.ends_at?;
        // Not from the speed: a ramp would move it on every tick.
        let end_tai = t.line.out?;
        let (on, od) = t.rate;
        let len = frames_of_ms(spec.duration_ms, on, od);
        if t.switching
            || t.speed <= 0.0
            || t.line.region.is_none()
            || len < 1
            || spec.kind == ReplayVideoTransitionType::Cut
            || self.joins.iter().any(|j| j.next.seq == next.seq)
        {
            return None;
        }
        let frame = t.to_end(ends_at);
        let lead = READ_LEAD_S * on as i64 / od.max(1) as i64;
        (frame < 0 && -frame <= len + lead).then(|| Need {
            next: Arc::clone(next),
            end_tai,
            frame,
            len,
        })
    }

    /// Plan the transition of `need` with the pictures read for it. Call with
    /// the tick `need` came from. It takes effect from the next tick on, or
    /// from this one through [`Self::tick`].
    pub(super) fn plan(&mut self, t: &VideoTick, need: &Need, outgoing: &Edge, incoming: &Edge) {
        let (Some(region), Some(ends_at), Some(spec)) = (
            t.line.region,
            t.line.ends_at,
            need.next.video_transition.as_ref(),
        ) else {
            return;
        };
        let (on, od) = t.rate;
        let next = &need.next;
        let period = t.period_ns();
        let done = self.taken(t.seq, region.start);
        let clip_start = need.frame - t.frames(t.tai - region.start, t.speed);
        let room = Room {
            in_media: incoming
                .pictures
                .media_frames(incoming.at, false, period * next.speed),
            out_media: outgoing
                .pictures
                .media_frames(outgoing.at, true, period * t.speed),
            not_before: need.frame.max(clip_start + done),
            next_end: clip_ticks((next.end - next.start).max(1), next.speed, 0, on, od),
        };
        let Some(window) = Window::new(spec, 0, room, t.rate) else {
            return;
        };
        let phase = (t.rt - ends_at) as f64 - need.frame as f64 * period;
        let first = (t.speed * (window.start as f64 * period + phase)).round() as i64;
        let Some(held) = outgoing.pictures.caps_at(outgoing.at + first.min(-1)) else {
            return;
        };
        let join = Join {
            window,
            next: Arc::clone(next),
            from: t.seq,
            out_end: region.end,
            end_tai: need.end_tai,
            out_speed: t.speed,
            phase,
            outgoing: outgoing.clone(),
            incoming: incoming.clone(),
            held,
            frame: need.frame,
            seen: (t.rt, t.tai),
            crossed: false,
            drawn: 0,
            drawn_frame: None,
            ended: None,
            queued_instead: None,
        };
        // Pictures that differ in more than their size are not blended: a
        // cut.
        if !join.fits(period) {
            return;
        }
        debug!(
            "Replay: video transition into a queued clip: {:?}",
            join.window
        );
        self.joins.push(join);
    }
}

/// What the reading thread brings.
struct Read {
    outgoing: Edge,
    incoming: Edge,
    /// Made and warmed up there, for pictures in device memory.
    gl: Option<GlBlender>,
    /// The same, for incoming pictures of another size.
    fitter: Option<GlFitter>,
}

/// The steps of a read for a transition. Each side takes its own in this
/// order, the two at once; GL setup follows both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadStep {
    Starting,
    OpenOutgoing,
    IndexOutgoing,
    DecodeOutgoing,
    OpenIncoming,
    IndexIncoming,
    DecodeIncoming,
    GlSetup,
}

/// The sides of a transition, as [`BothSides`] and [`ReadProgress`] number
/// them.
const OUTGOING: usize = 0;
const INCOMING: usize = 1;
const SIDES: [&str; 2] = ["outgoing", "incoming"];

impl ReadStep {
    fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting the thread",
            Self::OpenOutgoing => "opening the outgoing source",
            Self::IndexOutgoing => "reading the outgoing index",
            Self::DecodeOutgoing => "decoding the outgoing pictures",
            Self::OpenIncoming => "opening the incoming source",
            Self::IndexIncoming => "reading the incoming index",
            Self::DecodeIncoming => "decoding the incoming pictures",
            Self::GlSetup => "GL setup",
        }
    }

    /// The side it is a step of.
    fn side(self) -> Option<usize> {
        match self {
            Self::OpenOutgoing | Self::IndexOutgoing | Self::DecodeOutgoing => Some(OUTGOING),
            Self::OpenIncoming | Self::IndexIncoming | Self::DecodeIncoming => Some(INCOMING),
            Self::Starting | Self::GlSetup => None,
        }
    }
}

/// Where one side of a read is. Times are from the ask.
#[derive(Default)]
struct SideProgress {
    /// Each step begun, and when.
    steps: Vec<(ReadStep, Duration)>,
    ended: Option<Duration>,
    /// The time its segments took to fetch and to decode so far.
    fetching: Duration,
    decoding: Duration,
    /// The work under way on a segment, and since when.
    segment: Option<(Reading, Duration)>,
}

impl SideProgress {
    /// The time spent fetching and decoding, what is under way included.
    fn spent(&self, now: Duration) -> (Duration, Duration) {
        let (mut fetching, mut decoding) = (self.fetching, self.decoding);
        match self.segment {
            Some((Reading::Fetch, since)) => fetching += now.saturating_sub(since),
            Some((Reading::Decode, since)) => decoding += now.saturating_sub(since),
            _ => {}
        }
        (fetching, decoding)
    }

    /// Go on to `work` on a segment.
    fn turn(&mut self, work: Option<Reading>, now: Duration) {
        (self.fetching, self.decoding) = self.spent(now);
        self.segment = work.map(|w| (w, now));
    }
}

#[derive(Default)]
struct Steps {
    sides: [SideProgress; 2],
    /// When GL setup began.
    gl: Option<Duration>,
}

/// Where one read is (#1936): written by its threads, read for the log.
struct ReadProgress {
    asked: Instant,
    steps: Mutex<Steps>,
    /// The waits for room in the decoded budget, of this read and those
    /// before it for the same request.
    waited: BudgetWait,
}

impl ReadProgress {
    fn new() -> Self {
        Self {
            asked: Instant::now(),
            steps: Mutex::default(),
            waited: BudgetWait::default(),
        }
    }

    fn enter(&self, step: ReadStep) {
        let at = self.asked.elapsed();
        let mut steps = lock(&self.steps);
        match step.side() {
            Some(side) => steps.sides[side].steps.push((step, at)),
            None if step == ReadStep::GlSetup => steps.gl = Some(at),
            None => {}
        }
    }

    /// Side `side` goes on to `work` on a segment.
    fn segment(&self, side: usize, work: Reading) {
        let _ = (side, work);
    }

    fn end_side(&self, side: usize) {
        let at = self.asked.elapsed();
        let mut steps = lock(&self.steps);
        steps.sides[side].turn(None, at);
        steps.sides[side].ended = Some(at);
    }

    /// How long side `side` has run, from its first step.
    fn took(&self, side: usize) -> Duration {
        let steps = lock(&self.steps);
        let side = &steps.sides[side];
        let began = side.steps.first().map(|s| s.1);
        let ended = side.ended.unwrap_or_else(|| self.asked.elapsed());
        began.map_or(Duration::ZERO, |b| ended.saturating_sub(b))
    }

    /// What the read is doing, and for how long it has been at it.
    fn current(&self) -> String {
        let now = self.asked.elapsed();
        let steps = lock(&self.steps);
        let at = |step: ReadStep, since: Duration| {
            format!(
                "{} for {} ms",
                step.name(),
                now.saturating_sub(since).as_millis()
            )
        };
        if let Some(since) = steps.gl {
            return at(ReadStep::GlSetup, since);
        }
        let under_way: Vec<String> = steps
            .sides
            .iter()
            .filter(|s| s.ended.is_none())
            .filter_map(|s| s.steps.last())
            .rev()
            .take(1)
            .map(|&(step, since)| at(step, since))
            .collect();
        if !under_way.is_empty() {
            return under_way.join(", ");
        }
        let last_ended = steps.sides.iter().filter_map(|s| s.ended).max();
        match last_ended {
            Some(since) => format!(
                "joining the two sides for {} ms",
                now.saturating_sub(since).as_millis()
            ),
            None => at(ReadStep::Starting, Duration::ZERO),
        }
    }

    /// Each step so far with the time from the ask to its end, and what each
    /// side's segments took to fetch and to decode. A step the read is in
    /// ends now.
    fn ends(&self) -> String {
        let now = self.asked.elapsed();
        let steps = lock(&self.steps);
        let end = |name: &str, at: Duration| format!("{} {} ms", name, at.as_millis());
        let started = steps
            .sides
            .iter()
            .filter_map(|s| s.steps.first())
            .map(|s| s.1)
            .min();
        let mut ends = vec![end(ReadStep::Starting.name(), started.unwrap_or(now))];
        for side in &steps.sides {
            for (i, (step, _)) in side.steps.iter().enumerate() {
                let next = side.steps.get(i + 1).map(|s| s.1);
                ends.push(end(step.name(), next.or(side.ended).unwrap_or(now)));
            }
        }
        if steps.gl.is_some() {
            ends.push(end(ReadStep::GlSetup.name(), now));
        }
        let mut line = ends.join(", ");
        for (name, side) in SIDES.iter().zip(&steps.sides) {
            let decoding_reached = side
                .steps
                .iter()
                .any(|(s, _)| matches!(s, ReadStep::DecodeOutgoing | ReadStep::DecodeIncoming));
            if decoding_reached {
                let (fetching, decoding) = side.spent(now);
                line.push_str(&format!(
                    "; {name} segments: fetching {} ms, decoding {} ms",
                    fetching.as_millis(),
                    decoding.as_millis()
                ));
            }
        }
        line
    }

    #[cfg(test)]
    fn began(&self, step: ReadStep) -> Option<Duration> {
        let steps = lock(&self.steps);
        let side = &steps.sides[step.side()?];
        side.steps.iter().find(|s| s.0 == step).map(|s| s.1)
    }

    #[cfg(test)]
    fn ended(&self, side: usize) -> Option<Duration> {
        lock(&self.steps).sides[side].ended
    }

    #[cfg(test)]
    fn spent(&self, side: usize) -> (Duration, Duration) {
        lock(&self.steps).sides[side].spent(self.asked.elapsed())
    }
}

/// The line of a read that ended when its request was already dropped.
fn log_late_read(block_id: &str, seq: u64, progress: &ReadProgress) {
    info!(
        "Replay {}: read for the transition into queued clip {} ended after the transition \
         was given up or replaced; from the ask to the end of each step: {}",
        block_id,
        seq,
        progress.ends()
    );
}

/// Writes [`log_late_read`] once both sides of a read have let it go, if the
/// request was dropped by then: each side holds it while it runs.
struct LateLine {
    given_up: Arc<AtomicBool>,
    progress: Arc<ReadProgress>,
    block_id: String,
    seq: u64,
}

impl Drop for LateLine {
    fn drop(&mut self) {
        if self.given_up.load(Ordering::Relaxed) {
            log_late_read(&self.block_id, self.seq, &self.progress);
        }
    }
}

/// What the read of one side of a boundary needs, on whichever thread.
struct SideRead {
    player: Arc<ReplayPlayer>,
    open: Arc<OpenSource>,
    uri: String,
    /// The group's time at the boundary, in this clip.
    tai: i64,
    /// How far each way from there pictures are read.
    reach: i64,
    /// The pictures kept, from the boundary's.
    times: Vec<i64>,
    rate: (u32, u32),
    /// Opening the source, reading its index, decoding.
    steps: [ReadStep; 3],
    side: usize,
    given_up: Arc<AtomicBool>,
    both: Arc<BothSides>,
    progress: Arc<ReadProgress>,
}

impl SideRead {
    /// `Err(None)`: there is nothing to say about it (the request is given
    /// up, the player is stopping, or the other side failed).
    fn run(self) -> Result<Edge, Option<String>> {
        let answer = self.pictures();
        if answer.is_err() {
            self.both.fail();
        }
        self.progress.end_side(self.side);
        answer
    }

    fn pictures(&self) -> Result<Edge, Option<String>> {
        if self.given_up.load(Ordering::Relaxed) {
            return Err(None);
        }
        let [opening, index, decoding] = self.steps;
        self.progress.enter(opening);
        let source = self.player.edge_source(self.open.as_ref(), &self.uri)?;
        let at = self.tai.saturating_sub(source.offset_ns());
        let times: Vec<i64> = self.times.iter().map(|t| at + t).collect();
        self.progress.enter(index);
        let told = |reading: Reading| match reading {
            Reading::Listed => self.progress.enter(decoding),
            work => self.progress.segment(self.side, work),
        };
        let claim = self.both.side(self.side);
        let room = |bytes| {
            self.player
                .wait_for_room(&claim, bytes, &self.given_up, &self.progress.waited)
        };
        let pictures = self.player.read_pictures(
            &source,
            at - self.reach,
            at + self.reach,
            &times,
            self.rate,
            &told,
            &room,
        )?;
        Ok(Edge { pictures, at })
    }
}

/// The answer of the side read on its own thread, without waiting for it once
/// the request is given up.
fn join_side(
    side: &mpsc::Receiver<Result<Edge, Option<String>>>,
    given_up: &AtomicBool,
) -> Result<Edge, Option<String>> {
    loop {
        match side.recv_timeout(Duration::from_millis(5)) {
            Ok(answer) => return answer,
            Err(mpsc::RecvTimeoutError::Timeout) if given_up.load(Ordering::Relaxed) => {
                return Err(None)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Some("the outgoing read ended with no answer".into()))
            }
        }
    }
}

/// The pictures asked for one [`Need`].
struct Request {
    need: Need,
    out_uri: String,
    /// Running time of the latest read.
    asked_rt: i64,
    /// The reads asked for.
    asks: u32,
    /// How long before the boundary the first of them was asked for.
    first_lead_ms: i64,
    /// The reads that answered without pictures.
    failed: u32,
    /// Where the latest read is.
    progress: Arc<ReadProgress>,
    /// Where the read under way answers, a channel of its own for each.
    reading: Option<mpsc::Receiver<Option<Read>>>,
    held: Option<(Edge, Edge)>,
    /// The speed and phase the latest read asked for keeps pictures for.
    read_at: (f64, f64),
    /// The same for the read `held` came from.
    held_at: (f64, f64),
    /// Decoders opened by the reads that have answered.
    decoders: u32,
    /// The transition is planned, or is a cut.
    decided: bool,
    /// Set when the request is dropped, so that its thread stops early.
    given_up: Arc<AtomicBool>,
}

impl Drop for Request {
    fn drop(&mut self) {
        self.given_up.store(true, Ordering::Relaxed);
    }
}

/// The shaper of a playing player, the reading of the pictures it needs, the
/// blender and the fitter.
#[derive(Default)]
pub(super) struct LiveVideo {
    shaper: LiveShaper,
    request: Option<Request>,
    gl: Option<GlBlender>,
    fitter: Option<GlFitter>,
    /// The speed on the tick before.
    speed: f64,
    /// The tick before, for why pictures are asked for late.
    before: Option<why::Before>,
    cost: Cost,
    /// The player's, for the log.
    block_id: String,
    /// What this tick is done with, to be freed off it (see
    /// [`super::release`]).
    retired: Vec<Retired>,
    /// What the steps of the latest tick took.
    times: PictureTimes,
}

impl LiveVideo {
    /// The picture to push on this tick, of which `shown` (in `shown_caps`)
    /// is what the clip playing has, and the caps it is in: those of the
    /// output so far (`caps`) when the layout stays. During a transition the
    /// layout is the outgoing clip's. Never waits for the source: the reading
    /// is on a thread of its own.
    pub(super) fn apply(
        &mut self,
        player: &Arc<ReplayPlayer>,
        t: &VideoTick,
        shown: &gst::Buffer,
        shown_caps: &gst::Caps,
        caps: &gst::Caps,
    ) -> (gst::Buffer, gst::Caps) {
        self.times = PictureTimes::default();
        let out = self.shape_tick(player, t, shown, shown_caps, caps);
        // After `shape_tick`, so that its hold on a picture is gone too.
        let started = Instant::now();
        self.hand_over(player);
        self.times.hand_over = started.elapsed();
        self.say_busy(player);
        out
    }

    /// What the steps of the latest [`Self::apply`] took.
    pub(super) fn times(&self) -> PictureTimes {
        self.times
    }

    /// Forget the transitions, the request and the GL pipelines, as a new
    /// `LiveVideo` would, without freeing them on this thread.
    pub(super) fn reset(&mut self, player: &ReplayPlayer) {
        if let Some(r) = self.request.take() {
            self.retire_request(r);
        }
        self.retire_shaper();
        self.retire_gl();
        self.speed = 0.0;
        self.before = None;
        self.cost = Cost::default();
        self.times = PictureTimes::default();
        self.hand_over(player);
        self.say_busy(player);
    }

    /// Say whether a transition, or a request for one, is held. After
    /// [`Self::hand_over`], so that what it gave away is counted there.
    fn say_busy(&self, player: &ReplayPlayer) {
        let busy = !self.shaper.joins.is_empty() || self.request.is_some();
        player.holding.busy.store(busy, Ordering::Release);
    }

    fn retire_request(&mut self, request: Request) {
        // Now, not when it is freed: its thread stops early.
        request.given_up.store(true, Ordering::Relaxed);
        self.retired.push(Box::new(request));
    }

    fn retire_shaper(&mut self) {
        let old = std::mem::take(&mut self.shaper);
        if !old.joins.is_empty() || !old.retired.is_empty() {
            self.retired.push(Box::new(old));
        }
    }

    fn retire_gl(&mut self) {
        if let Some(old) = self.gl.take() {
            self.retired.push(Box::new(old));
        }
        if let Some(old) = self.fitter.take() {
            self.retired.push(Box::new(old));
        }
    }

    /// Hand what is done with to the release thread.
    fn hand_over(&mut self, player: &ReplayPlayer) {
        for join in self.shaper.retired.drain(..) {
            self.retired.push(Box::new(join));
        }
        if !self.retired.is_empty() {
            player.hand_over(std::mem::take(&mut self.retired));
        }
    }

    /// [`Self::apply`] without the freeing.
    fn shape_tick(
        &mut self,
        player: &Arc<ReplayPlayer>,
        t: &VideoTick,
        shown: &gst::Buffer,
        shown_caps: &gst::Caps,
        caps: &gst::Caps,
    ) -> (gst::Buffer, gst::Caps) {
        if self.block_id.is_empty() {
            self.block_id.clone_from(&player.block_id);
        }
        let started = Instant::now();
        self.read_ahead(player, t, caps);
        self.times.read_ahead = started.elapsed();
        let started = Instant::now();
        let shape = self.shaper_tick(t, &player.stats);
        self.times.shaper = started.elapsed();
        let layout = in_layout(caps, shape.held.as_ref().unwrap_or(shown_caps), t.rate);
        if shape.op == Composite::default() && same_layout(shown_caps, &layout) {
            // A transition holds the layout also on a frame with nothing to
            // render: its report waits for the end.
            if shape.held.is_none() {
                self.cost.report(&self.block_id);
            }
            return (shown.clone(), layout);
        }
        self.times.first_tick = self.cost.ticks == 0;
        let started = Instant::now();
        let rendered = self.render(player, &shape, shown, shown_caps, &layout);
        self.times.render = started.elapsed();
        let period = Duration::from_nanos(t.period_ns() as u64);
        self.cost.tick(started.elapsed(), period);
        match rendered {
            Ok(picture) => (picture, layout),
            Err(e) => {
                warn!(
                    "Replay {}: video transition given up, a cut: {}",
                    player.block_id, e
                );
                self.cost.report(&self.block_id);
                self.retire_shaper();
                self.retire_gl();
                (shown.clone(), in_layout(caps, shown_caps, t.rate))
            }
        }
    }

    /// [`LiveShaper::tick`], with the frames it took counted and a
    /// transition it ended early said.
    fn shaper_tick(&mut self, t: &VideoTick, stats: &PlayerStats) -> Shape {
        let shape = self.shaper.tick(t);
        let tally = std::mem::take(&mut self.shaper.tally);
        self.cost.tally.planned += tally.planned;
        self.cost.tally.drawn += tally.drawn;
        self.cost.tally.without += tally.without;
        for join in &mut self.shaper.retired {
            if let Some(end) = join.ended.take() {
                why::log_end(&self.block_id, stats, join, end);
            }
        }
        shape
    }

    /// The picture `shape` makes of `shown`, in `layout`.
    fn render(
        &mut self,
        player: &ReplayPlayer,
        shape: &Shape,
        shown: &gst::Buffer,
        shown_caps: &gst::Caps,
        layout: &gst::Caps,
    ) -> Result<gst::Buffer, String> {
        self.retire_replaced_gl(shape, shown_caps, layout);
        let started = Instant::now();
        let shown = self.fit_timed(player, shown_caps, layout, shown)?;
        if shape.op == Composite::default() {
            self.cost.fit_max = self.cost.fit_max.max(started.elapsed());
            return Ok(shown);
        }
        let other = match shape.other.as_ref().zip(shape.other_caps.as_ref()) {
            Some((b, from)) => Some(self.fit_timed(player, from, layout, b)?),
            None => None,
        };
        let other = other.as_ref().unwrap_or(&shown);
        self.cost.fit_max = self.cost.fit_max.max(started.elapsed());
        let (first, second) = match shape.op.blend {
            Some(_) if shape.incoming_shown => (other, &shown),
            Some(_) => (&shown, other),
            None => (other, other),
        };
        let started = Instant::now();
        ready_blender(&mut self.gl, player, layout)?;
        self.times.gl_setup += started.elapsed();
        let blending = Instant::now();
        let blended = blend_pictures(&mut self.gl, player, layout, first, second, &shape.op);
        self.times.blend = blending.elapsed();
        self.cost.blend_max = self.cost.blend_max.max(started.elapsed());
        blended
    }

    /// [`fit_picture`], with making its fitter timed apart from the fit.
    fn fit_timed(
        &mut self,
        player: &ReplayPlayer,
        from: &gst::Caps,
        to: &gst::Caps,
        picture: &gst::Buffer,
    ) -> Result<gst::Buffer, String> {
        let started = Instant::now();
        ready_fitter(&mut self.fitter, player, from, to)?;
        self.times.gl_setup += started.elapsed();
        let started = Instant::now();
        let fitted = fit_picture(&mut self.fitter, player, from, to, picture);
        self.times.fit += started.elapsed();
        fitted
    }

    /// Retire the blender or fitter that rendering `shape` into `layout`
    /// would replace, and so tear down on this thread.
    fn retire_replaced_gl(&mut self, shape: &Shape, shown_caps: &gst::Caps, layout: &gst::Caps) {
        if caps_memory(layout) == FrameMemory::System {
            return;
        }
        let other = shape.other_caps.as_ref();
        for from in [Some(shown_caps), other].into_iter().flatten() {
            let replaced = !same_layout(from, layout)
                && self.fitter.as_ref().is_some_and(|f| !f.takes(from, layout));
            if let Some(old) = self.fitter.take_if(|_| replaced) {
                self.retired.push(Box::new(old));
            }
        }
        let replaced =
            shape.op != Composite::default() && self.gl.as_ref().is_some_and(|g| !g.takes(layout));
        if let Some(old) = self.gl.take_if(|_| replaced) {
            self.retired.push(Box::new(old));
        }
    }

    fn read_ahead(&mut self, player: &Arc<ReplayPlayer>, t: &VideoTick, caps: &gst::Caps) {
        let fitted = self.fitter.as_ref().map(GlFitter::caps);
        self.plan_ahead(
            t,
            &player.stats,
            &player.holding.read_decoders,
            // The source of the clip playing: the one shown.
            || player.current().uri.clone(),
            |gl, request| Self::ask(gl, fitted.as_ref(), player, request, t, caps),
        );
    }

    /// Ask for the pictures of the transition ahead with `ask`, once, and plan
    /// it with what has come. Nothing is planned while the speed is changing:
    /// the next change would end it with a cut.
    fn plan_ahead(
        &mut self,
        t: &VideoTick,
        stats: &PlayerStats,
        read_decoders: &AtomicUsize,
        out_uri: impl FnOnce() -> Option<String>,
        mut ask: impl FnMut(Option<&GlBlender>, &mut Request),
    ) {
        let steady = (t.speed - self.speed).abs() < 1e-9;
        self.speed = t.speed;
        let before = self.before.replace(why::Before::of(t));
        // Looked at before the next transition's need, which would replace the
        // request without a word.
        let late = self
            .request
            .take_if(|r| !r.decided && r.held.is_none() && t.reached(r.need.next.seq));
        if let Some(r) = late {
            stats.transitions_given_up.fetch_add(1, Ordering::Relaxed);
            let open = read_decoders.load(Ordering::Relaxed);
            self.give_up(t, r, Some(open));
        }
        let Some(need) = self.shaper.need(t) else {
            // Play left it, or the pictures are not to be used yet.
            if let Some(r) = self.request.take() {
                if r.decided {
                    self.retire_request(r);
                } else {
                    self.give_up(t, r, None);
                }
            }
            return;
        };
        let Some(out_uri) = out_uri() else {
            return;
        };
        let read_at = (t.speed, t.line.ends_at.map_or(0.0, |e| t.phase(e)));
        let same = self.request.as_ref().is_some_and(|r| {
            same_video(&r.need.next, &need.next)
                && r.out_uri == out_uri
                && ((r.need.end_tai - need.end_tai) as f64).abs() <= TOLERANCE_NS
        });
        if !same {
            why::log_ask(
                &self.block_id,
                self.request.as_ref(),
                before,
                t,
                &need,
                &out_uri,
            );
            let mut request = Request {
                need: need.clone(),
                out_uri,
                asked_rt: t.rt,
                asks: 1,
                first_lead_ms: (-need.frame as f64 * t.period_ns() / 1e6).round() as i64,
                failed: 0,
                progress: Arc::new(ReadProgress::new()),
                reading: None,
                held: None,
                read_at,
                held_at: read_at,
                decoders: 0,
                decided: false,
                given_up: Arc::default(),
            };
            ask(self.gl.as_ref(), &mut request);
            if let Some(old) = self.request.replace(request) {
                self.retire_request(old);
            }
        }
        let Some(mut r) = self.request.take() else {
            return;
        };
        if let Some(answer) = r.reading.as_ref().map(|c| c.try_recv()) {
            if !matches!(answer, Err(mpsc::TryRecvError::Empty)) {
                r.reading = None;
                if let Ok(Some(read)) = answer {
                    info!(
                        "Replay {}: pictures for the transition into queued clip {} are in, \
                         {:.0} ms before the boundary and {} ms after they were asked for",
                        self.block_id,
                        need.next.seq,
                        -need.frame as f64 * t.period_ns() / 1e6,
                        (t.rt - r.asked_rt) / 1_000_000
                    );
                    // The ones replaced are torn down off the tick.
                    if let Some(new) = read.gl {
                        if let Some(old) = self.gl.replace(new) {
                            self.retired.push(Box::new(old));
                        }
                    }
                    if let Some(new) = read.fitter {
                        if let Some(old) = self.fitter.replace(new) {
                            self.retired.push(Box::new(old));
                        }
                    }
                    r.decoders += [&read.outgoing, &read.incoming]
                        .iter()
                        .filter_map(|e| e.pictures.account.as_ref())
                        .map(|a| a.decoders)
                        .sum::<u32>();
                    if let Some(old) = r.held.replace((read.outgoing, read.incoming)) {
                        self.retired.push(Box::new(old));
                    }
                    r.held_at = r.read_at;
                } else {
                    r.failed += 1;
                }
            }
        }
        if !r.decided {
            let step = t.period_ns() * t.speed;
            let next_step = t.period_ns() * need.next.speed;
            // All the recording the transition can use: reading again would
            // not change it.
            let complete = r.held.as_ref().is_some_and(|(o, i)| {
                o.pictures.media_frames(o.at, true, step) > need.len
                    && i.pictures.media_frames(i.at, false, next_step) > need.len
            });
            // Pictures were left out, and play now takes other times than
            // those kept in the ones held: read again, and wait for that
            // read until the transition must be planned.
            let thinned = r.held.as_ref().is_some_and(|(o, i)| {
                [o, i]
                    .iter()
                    .filter_map(|e| e.pictures.account.as_ref())
                    .any(|a| a.kept < a.decoded)
            });
            let moved = t.speed * (read_at.1 - r.held_at.1);
            let stale = thinned
                && ((read_at.0 - r.held_at.0).abs() > 1e-9 || moved.abs() > SLACK_NS as f64);
            // Pictures thinned for a speed that is still changing would not
            // be used: wait for a steady one.
            let again = if thinned {
                steady && (!complete || stale)
            } else {
                !complete
            };
            let due = -need.frame <= need.len + (t.rate.0 / t.rate.1.max(1) / 5) as i64;
            let now = steady && ((complete && !stale) || due);
            if let Some((outgoing, incoming)) = r.held.as_ref().filter(|_| now) {
                self.shaper.plan(t, &need, outgoing, incoming);
                r.decided = true;
                let seq = need.next.seq;
                let side = |e: &Edge| {
                    e.pictures
                        .account
                        .as_deref()
                        .map_or((0, 0, 0), |a| (a.kept, a.decoded, a.bytes))
                };
                let (out, into) = (side(outgoing), side(incoming));
                info!(
                    "Replay {}: pictures for the transition into queued clip {}: outgoing {} \
                     kept of {} ({} bytes), incoming {} kept of {} ({} bytes), {} decoder(s) \
                     opened",
                    self.block_id, seq, out.0, out.1, out.2, into.0, into.1, into.2, r.decoders
                );
                let waited = r.progress.waited.total();
                let planned = self.shaper.joins.iter().find(|j| j.next.seq == seq);
                let frames = planned.map_or(0, |j| j.window.end - j.window.start);
                if !waited.is_zero() && frames < need.len {
                    let outcome = match planned {
                        Some(_) => format!("shortened to {frames} of {} frames", need.len),
                        None => "a cut".to_string(),
                    };
                    self.warn_waited(&need.next, waited, &outcome);
                }
                match planned {
                    Some(j) => info!(
                        "Replay {}: transition into queued clip {} planned {:.0} ms before \
                         the boundary: {:?}, asked for {} frames",
                        self.block_id,
                        seq,
                        -need.frame as f64 * t.period_ns() / 1e6,
                        j.window,
                        need.len
                    ),
                    None => info!(
                        "Replay {}: no video transition into queued clip {}: a cut",
                        self.block_id, seq
                    ),
                }
            } else if again && r.reading.is_none() && t.rt - r.asked_rt >= RETRY_NS {
                r.asked_rt = t.rt;
                r.asks += 1;
                let waited = r.progress.waited.total();
                r.progress = Arc::new(ReadProgress::new());
                r.progress.waited.add(waited);
                r.read_at = read_at;
                ask(self.gl.as_ref(), &mut r);
            }
        }
        self.request = Some(r);
    }

    /// Drop `request`, undecided, and say where its read was. With
    /// `late_with`, the read decoders open, the boundary came before the
    /// pictures: the transition is a cut, and a warning.
    fn give_up(&mut self, t: &VideoTick, mut r: Request, late_with: Option<usize>) {
        let read = match r.reading.as_ref().map(|c| c.try_recv()) {
            Some(Err(mpsc::TryRecvError::Empty)) => {
                let doing = r.progress.current();
                let ends = late_with.map_or_else(String::new, |_| {
                    format!(
                        "; from the ask to the end of each step so far: {}",
                        r.progress.ends()
                    )
                });
                format!("a read was under way, {doing}{ends}")
            }
            Some(Ok(Some(pictures))) => {
                // Freed off the tick, like the rest.
                self.retired.push(Box::new(pictures));
                "no read was under way, the last one's pictures not yet taken".into()
            }
            Some(_) => {
                r.failed += 1;
                "no read was under way".into()
            }
            None => "no read was under way".to_string(),
        };
        let clip = r
            .need
            .next
            .client_ref
            .as_ref()
            .map_or_else(String::new, |c| format!(" (client_ref {c:?})"));
        let line = format!(
            "Replay {}: transition into queued clip {}{} given up undecided, \
             {} ms after its pictures were last asked for; asked {} time(s), \
             first {} ms before the boundary; {} read(s) answered without \
             pictures; {}",
            self.block_id,
            r.need.next.seq,
            clip,
            (t.rt - r.asked_rt) / 1_000_000,
            r.asks,
            r.first_lead_ms,
            r.failed,
            read
        );
        let waited = r.progress.waited.total();
        match late_with {
            // Its own warning, so that the two causes can be told apart.
            Some(open) if !waited.is_zero() => {
                self.warn_waited(&r.need.next, waited, "a cut");
                info!("{line}; {open} read decoder(s) open");
            }
            Some(open) => {
                warn!("{line}; {open} read decoder(s) open; a cut, its pictures were late")
            }
            None => info!("{line}"),
        }
        self.retire_request(r);
    }

    /// Say that waiting for room in the decoded budget cost the transition
    /// into `next`.
    fn warn_waited(&self, next: &QueueItem, waited: Duration, outcome: &str) {
        let clip = next
            .client_ref
            .as_ref()
            .map_or_else(String::new, |c| format!(" (client_ref {c:?})"));
        warn!(
            "Replay {}: the transition into queued clip {}{} is {}: its read waited {} ms \
             for room in the decoded budget",
            self.block_id,
            next.seq,
            clip,
            outcome,
            waited.as_millis()
        );
    }

    /// Read the pictures of `request` on threads of their own: the two sides
    /// at once (#2107).
    fn ask(
        gl: Option<&GlBlender>,
        fitted: Option<&(gst::Caps, gst::Caps)>,
        player: &Arc<ReplayPlayer>,
        request: &mut Request,
        t: &VideoTick,
        caps: &gst::Caps,
    ) {
        let Some(open) = player.switching.clone() else {
            return;
        };
        let player = Arc::clone(player);
        let need = request.need.clone();
        let out_uri = request.out_uri.clone();
        let rate = t.rate;
        let (out_step, in_step) = (
            t.period_ns() * t.speed,
            t.period_ns() * request.need.next.speed,
        );
        let end_tai = request.need.end_tai;
        // The source times the transition can take, from the boundary's:
        // the outgoing clip's from it on, the incoming one's up to it.
        let (speed, phase) = request.read_at;
        let period = t.period_ns();
        let times = |speed: f64, frames: std::ops::RangeInclusive<i64>| -> Vec<i64> {
            frames
                .map(|f| (speed * (f as f64 * period + phase)).round() as i64 + SLACK_NS)
                .collect()
        };
        let len = request.need.len;
        let mut out_times = times(speed, 0..=len);
        let mut in_times = times(request.need.next.speed, -len - 1..=-1);
        // And the pictures the GL warm-up takes.
        out_times.push(-1);
        in_times.push(0);
        let need_gl = gl.is_none_or(|g| !g.takes(caps));
        let caps = caps.clone();
        let fitted = fitted.cloned();
        let given_up = Arc::clone(&request.given_up);
        let progress = Arc::clone(&request.progress);
        let late = Arc::new(LateLine {
            given_up: Arc::clone(&request.given_up),
            progress: Arc::clone(&request.progress),
            block_id: player.block_id.clone(),
            seq: request.need.next.seq,
        });
        let its_late = Arc::clone(&late);
        let block_id = player.block_id.clone();
        let threads = player.threads.clone();
        let job = move || -> Result<Read, Option<String>> {
            let in_uri = need
                .next
                .source_for(&player.block_id)
                .map_or(out_uri.as_str(), |s| s.uri.as_str())
                .to_string();
            // One frame more than a transition can reach, each way.
            let reach = |step: f64| (step * (need.len + 1) as f64).ceil() as i64;
            // `None`, as for a stopping player: nothing to say about it.
            let wanted = || -> Result<(), Option<String>> {
                if given_up.load(Ordering::Relaxed) {
                    return Err(None);
                }
                Ok(())
            };
            wanted()?;
            let both = Arc::new(BothSides::default());
            let side = |side: usize,
                        uri: String,
                        tai: i64,
                        step: f64,
                        times: Vec<i64>,
                        steps: [ReadStep; 3]| SideRead {
                player: Arc::clone(&player),
                open: Arc::clone(&open),
                uri,
                tai,
                reach: reach(step),
                times,
                rate,
                steps,
                side,
                given_up: Arc::clone(&given_up),
                both: Arc::clone(&both),
                progress: Arc::clone(&progress),
            };
            let steps = [
                ReadStep::OpenOutgoing,
                ReadStep::IndexOutgoing,
                ReadStep::DecodeOutgoing,
            ];
            let outgoing = side(
                OUTGOING,
                out_uri.clone(),
                end_tai,
                out_step,
                out_times,
                steps,
            );
            let steps = [
                ReadStep::OpenIncoming,
                ReadStep::IndexIncoming,
                ReadStep::DecodeIncoming,
            ];
            let incoming = side(INCOMING, in_uri, need.next.start, in_step, in_times, steps);
            // The outgoing side on a second thread, the incoming one here.
            let (tx, rx) = mpsc::sync_channel(1);
            let name = format!("replay-read-out-{}", player.block_id);
            player
                .threads
                .spawn_thread(name, move || {
                    let answer = outgoing.run();
                    // Before the answer: the read's own thread lets it go last.
                    drop(its_late);
                    let _ = tx.send(answer);
                })
                .map_err(|e| Some(format!("no thread for the outgoing pictures: {e}")))?;
            let outgoing = join_side(&rx, &given_up);
            let incoming = incoming.run();
            let (outgoing, incoming) = match (outgoing, incoming) {
                (Ok(outgoing), Ok(incoming)) => (outgoing, incoming),
                // The side that only stopped for the other has nothing to say.
                (Err(a), Err(b)) => return Err(a.or(b)),
                (Err(e), _) | (_, Err(e)) => return Err(e),
            };
            let joined = Instant::now();
            wanted()?;
            let memory = caps_memory(&caps);
            let mut gl = None;
            let mut fitter = None;
            if memory != FrameMemory::System {
                progress.enter(ReadStep::GlSetup);
                // The layout the transition holds the output in.
                let held = outgoing.pictures.caps_at(outgoing.at - 1);
                let layout = held.map_or_else(|| caps.clone(), |h| in_layout(&caps, &h, rate));
                let anchor = player.appsrc.upgrade().ok_or(None)?;
                // The first use of each sets up textures and shaders: done
                // here, not on a tick.
                let from = incoming.pictures.caps_at(incoming.at).filter(|from| {
                    !same_layout(from, &layout)
                        && fits_into(&layout, from)
                        && fitted
                            .as_ref()
                            .is_none_or(|(f, to)| f != from || *to != layout)
                });
                if let Some(from) = from {
                    let mut new = GlFitter::new(
                        &from,
                        &layout,
                        memory,
                        Some(anchor.upcast_ref()),
                        &player.threads,
                    )
                    .map_err(Some)?;
                    new.list_in(&player.holding.gl);
                    if let Some(picture) = incoming.pictures.at(incoming.at) {
                        new.fit(&picture).map_err(Some)?;
                    }
                    fitter = Some(new);
                }
                if need_gl || layout != caps {
                    let mut blender =
                        GlBlender::new(&layout, memory, Some(anchor.upcast_ref()), &player.threads)
                            .map_err(Some)?;
                    blender.list_in(&player.holding.gl);
                    // The outgoing picture twice: it is in the layout held.
                    if let Some(a) = outgoing.pictures.at(outgoing.at - 1) {
                        let op = Composite {
                            blend: Some(Blend::Mix(0.5)),
                            ..Default::default()
                        };
                        blender.blend(&a, &a, &op).map_err(Some)?;
                    }
                    gl = Some(blender);
                }
            }
            info!(
                "Replay {}: read for the transition into queued clip {}: outgoing {} ms, \
                 incoming {} ms, GL setup {} ms",
                player.block_id,
                need.next.seq,
                progress.took(OUTGOING).as_millis(),
                progress.took(INCOMING).as_millis(),
                joined.elapsed().as_millis()
            );
            Ok(Read {
                outgoing,
                incoming,
                gl,
                fitter,
            })
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let seq = request.need.next.seq;
        let name = format!("replay-read-{block_id}");
        let spawned = threads.spawn_thread(name, move || {
            let answer = job().map_err(|e| {
                // `None`: the player is stopping, or the request is gone.
                if let Some(e) = e {
                    warn!(
                        "Replay: no pictures read for a transition into queued clip {}: {}",
                        seq, e
                    );
                }
            });
            // Before the answer, which may get the request dropped.
            drop(late);
            // Refused when the request was given up.
            let _ = tx.send(answer.ok());
        });
        match spawned {
            Ok(()) => request.reading = Some(rx),
            Err(e) => warn!("Replay: no thread to read a transition's pictures: {}", e),
        }
    }
}

#[cfg(test)]
mod tests;
