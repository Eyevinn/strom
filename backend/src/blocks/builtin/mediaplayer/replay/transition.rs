//! Audio transitions between clips: the gains of the outgoing and the
//! incoming clip per output sample, and the mix they give. Plain Rust on
//! sample numbers of the output's running-time clock, with no dependency on
//! how the clips are played.
//!
//! A transition is two ramps: the outgoing gain falls over one, the incoming
//! gain rises over the other. It is shortened to the media the clips have
//! beyond the boundary, and never starts before `not_before` (the end of the
//! transition before it). A clip that does not play at 1x is silent, so the
//! other one fades to or from silence.

use super::audio::{self, AudioStore, TrackMask, CHANNELS, FADE, RATE};
use std::sync::Arc;
use strom_types::replay::{
    ReplayTransition, ReplayTransitionAlignment, ReplayTransitionCurve, ReplayTransitionType,
};

/// A transition's shortest ramp, and a cut's: today's 5 ms fade.
const CUT: i64 = FADE as i64;

/// The samples in `ms` of output time.
pub fn samples_of_ms(ms: i64) -> i64 {
    ms * RATE / 1000
}

/// Whether a clip at `speed` is heard: only at exactly 1x.
pub fn heard(speed: f64) -> bool {
    (speed - 1.0).abs() < 1e-9
}

/// One clip at a boundary.
#[derive(Debug, Clone, Copy)]
pub struct Side {
    pub speed: f64,
    /// Samples of audio it has beyond the boundary: the outgoing clip's after
    /// its Out, the incoming clip's before its In.
    pub media: i64,
}

impl Side {
    /// The media that limits a transition: a silent clip limits nothing.
    fn limit(&self) -> i64 {
        if heard(self.speed) {
            self.media.max(0)
        } else {
            i64::MAX
        }
    }
}

/// A transition placed on the output's samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    /// The outgoing gain falls from 1 to 0 over `[start, end)`.
    out_ramp: (i64, i64),
    /// The incoming gain rises from 0 to 1 over `[start, end)`.
    in_ramp: (i64, i64),
    curve: ReplayTransitionCurve,
    out_heard: bool,
    in_heard: bool,
}

/// How far into the ramp sample `s` is, 0 to 1. The last sample of a ramp is
/// 1, as in the player's 5 ms fades.
fn progress((a, b): (i64, i64), s: i64) -> f64 {
    if s < a {
        0.0
    } else if s >= b {
        1.0
    } else {
        (s - a + 1) as f64 / (b - a) as f64
    }
}

impl Plan {
    /// The transition `spec` (`None`: a cut) at `boundary`, the sample on
    /// which the picture changes.
    pub fn new(
        spec: Option<&ReplayTransition>,
        boundary: i64,
        outgoing: Side,
        incoming: Side,
        not_before: i64,
    ) -> Self {
        // The window the clips have media for.
        let lo = boundary.saturating_sub(incoming.limit());
        let hi = boundary.saturating_add(outgoing.limit());
        let offset = spec.map_or(0, |t| samples_of_ms(t.offset_ms));
        let plan = |out_ramp, in_ramp, curve| Self {
            out_ramp,
            in_ramp,
            curve,
            out_heard: heard(outgoing.speed),
            in_heard: heard(incoming.speed),
        };
        let cut = || {
            let c = (boundary + offset).clamp(lo, hi).max(not_before);
            plan((c, c + CUT), (c, c + CUT), ReplayTransitionCurve::Linear)
        };
        let Some(t) = spec else {
            return cut();
        };
        let len = samples_of_ms(t.duration_ms);
        let s0 = offset
            + match t.alignment {
                ReplayTransitionAlignment::Centred => boundary - len / 2,
                ReplayTransitionAlignment::Start => boundary,
                ReplayTransitionAlignment::End => boundary - len,
            };
        let e0 = s0 + len;
        let linear = ReplayTransitionCurve::Linear;
        match t.kind {
            ReplayTransitionType::Cut => cut(),
            ReplayTransitionType::Mix => {
                let (s, e) = (s0.max(lo).max(not_before), e0.min(hi));
                if e - s < CUT {
                    return cut();
                }
                plan((s, e), (s, e), t.curve)
            }
            ReplayTransitionType::FadeIn => {
                let s = s0.clamp(lo, hi);
                let e = e0.min(s.saturating_add(len));
                let s = s.max(not_before);
                if e - s < CUT {
                    return cut();
                }
                plan((s, s + CUT), (s, e), linear)
            }
            ReplayTransitionType::FadeOut => {
                let e = e0.clamp(lo, hi);
                let s = s0.max(e.saturating_sub(len)).max(not_before);
                if e - s < CUT {
                    return cut();
                }
                plan((s, e), (e, e + CUT), linear)
            }
            ReplayTransitionType::VFade => {
                let m = (s0 + len / 2).clamp(lo, hi);
                let s = s0.max(m - len / 2).max(not_before);
                let e = e0.min(m + len / 2);
                if m - s < CUT || e - m < CUT {
                    return cut();
                }
                plan((s, m), (m, e), linear)
            }
        }
    }

    /// The first sample that differs from the outgoing clip alone.
    pub fn start(&self) -> i64 {
        self.out_ramp.0.min(self.in_ramp.0)
    }

    /// The sample from which the incoming clip is heard alone.
    pub fn end(&self) -> i64 {
        self.out_ramp.1.max(self.in_ramp.1)
    }

    /// The `(outgoing, incoming)` gain at sample `s`.
    pub fn gains(&self, s: i64) -> (f32, f32) {
        let (o, i) = (progress(self.out_ramp, s), progress(self.in_ramp, s));
        let (o, i) = match self.curve {
            ReplayTransitionCurve::Linear => (1.0 - o, i),
            ReplayTransitionCurve::EqualPower => {
                let quarter = std::f64::consts::FRAC_PI_2;
                // `cos` of a quarter turn is not quite 0.
                let out = if o >= 1.0 { 0.0 } else { (o * quarter).cos() };
                (out, (i * quarter).sin())
            }
        };
        (
            if self.out_heard { o as f32 } else { 0.0 },
            if self.in_heard { i as f32 } else { 0.0 },
        )
    }
}

/// The audio of one side of a boundary.
#[derive(Clone)]
pub struct ClipAudio {
    pub store: Arc<AudioStore>,
    /// The clip's own tracks.
    pub mask: TrackMask,
    /// The store's sample that plays at the boundary.
    pub at_boundary: i64,
}

/// One boundary with a transition: its plan and both clips' audio (`None`
/// for a silent one).
#[derive(Clone)]
pub struct Join {
    plan: Plan,
    boundary: i64,
    /// The output samples `[from, until)` the join makes.
    from: i64,
    until: i64,
    outgoing: Option<ClipAudio>,
    incoming: Option<ClipAudio>,
}

impl Join {
    /// `not_before` is the one the plan was made with.
    pub fn new(
        plan: Plan,
        boundary: i64,
        not_before: i64,
        outgoing: Option<ClipAudio>,
        incoming: Option<ClipAudio>,
    ) -> Self {
        Self {
            plan,
            boundary,
            // Past the boundary the outgoing clip is no longer what is
            // played, so a late transition takes over there.
            from: plan.start().min(boundary.max(not_before)),
            // The player's own 5 ms fade at the boundary is replaced too.
            until: plan.end().max(boundary + CUT),
            outgoing,
            incoming,
        }
    }

    pub fn until(&self) -> i64 {
        self.until
    }

    /// The same join with track `k` alone on both sides, for its pad.
    pub fn only(&self, k: usize) -> Self {
        let narrow = |side: &Option<ClipAudio>| {
            side.as_ref().map(|c| ClipAudio {
                mask: c.mask.just(k),
                ..c.clone()
            })
        };
        Self {
            outgoing: narrow(&self.outgoing),
            incoming: narrow(&self.incoming),
            ..self.clone()
        }
    }

    /// Replace the samples of `buf` (output samples from `first`) that are
    /// this join's with the mix of its two clips. Whether any were.
    pub fn apply(&self, first: i64, buf: &mut [f32]) -> bool {
        let n = (buf.len() / CHANNELS) as i64;
        let (a, b) = (first.max(self.from), (first + n).min(self.until));
        if b <= a {
            return false;
        }
        let len = (b - a) as usize * CHANNELS;
        let read = |side: &Option<ClipAudio>| {
            let mut out = vec![0.0f32; len];
            if let Some(c) = side {
                c.store
                    .read_faded(c.at_boundary + (a - self.boundary), c.mask, &mut out);
            }
            out
        };
        let (old, new) = (read(&self.outgoing), read(&self.incoming));
        let at = (a - first) as usize * CHANNELS;
        for (i, out) in buf[at..at + len].iter_mut().enumerate() {
            let (go, gi) = self.plan.gains(a + (i / CHANNELS) as i64);
            *out = old[i] * go + new[i] * gi;
        }
        true
    }
}

/// A linear fade of the output itself: the first clip's fade-in, the last
/// clip's fade-out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fade {
    pub start: i64,
    pub end: i64,
    /// From silence up to full level, else down to silence.
    pub rising: bool,
}

impl Fade {
    /// Fade the samples of `buf` (output samples from `first`) that are in
    /// the fade. The first sample of a rising fade and the last of a falling
    /// one are silent. Whether any were touched.
    pub fn apply(&self, first: i64, buf: &mut [f32]) -> bool {
        let n = (buf.len() / CHANNELS) as i64;
        let (a, b) = (first.max(self.start), (first + n).min(self.end));
        if b <= a {
            return false;
        }
        let len = (self.end - self.start) as f32;
        for s in a..b {
            let done = if self.rising {
                s - self.start
            } else {
                self.end - 1 - s
            };
            let at = (s - first) as usize * CHANNELS;
            for v in &mut buf[at..at + CHANNELS] {
                *v *= done as f32 / len;
            }
        }
        true
    }
}

/// The samples of audio `store` has from `at` on (`after`), else up to `at`,
/// in the tracks of `mask`, within the recording `recorded`. `None` when the
/// tracks have no audio at all.
pub fn media_beyond(
    store: &AudioStore,
    mask: TrackMask,
    recorded: &[(i64, i64)],
    at: i64,
    after: bool,
) -> Option<i64> {
    let covered = store.coverage(mask);
    if covered.is_empty() {
        return None;
    }
    Some(reach(&covered, at, after).min(recorded_beyond(recorded, at, after)))
}

/// The samples the recording `recorded` has from `at` on (`after`), else up
/// to `at`.
pub fn recorded_beyond(recorded: &[(i64, i64)], at: i64, after: bool) -> i64 {
    reach(&audio::merge_spans(recorded.to_vec()), at, after)
}

/// How far the one of `spans` holding `at` goes from there.
fn reach(spans: &[(i64, i64)], at: i64, after: bool) -> i64 {
    spans
        .iter()
        .find(|(a, b)| {
            if after {
                *a <= at && at < *b
            } else {
                *a < at && at <= *b
            }
        })
        .map_or(0, |(a, b)| if after { b - at } else { at - a })
}

#[cfg(test)]
mod tests;
