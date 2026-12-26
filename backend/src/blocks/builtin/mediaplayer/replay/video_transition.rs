//! Video transitions between clips: which output frames a transition or a
//! fade covers, and what each of those frames is made of. Plain Rust on
//! output frame numbers, with no dependency on how the pictures are blended.
//!
//! A transition covers `[start, end)`; the picture changes clip on the
//! boundary inside it. It is shortened to the media the clips have beyond the
//! boundary, and never starts before the transition before it has ended.

use strom_types::effects::parse_hex_rgb;
use strom_types::replay::{
    ReplayTransitionAlignment, ReplayVideoFade, ReplayVideoTransition, ReplayVideoTransitionType,
    ReplayWipeDirection,
};

/// The video transition and fades of one clip of a list.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClipVideo {
    /// Into this clip from the one before; not used on the first clip.
    pub transition: Option<ReplayVideoTransition>,
    /// From a colour, at the start; used on the first clip only.
    pub fade_in: Option<ReplayVideoFade>,
    /// To a colour, at the end; used on the last clip only.
    pub fade_out: Option<ReplayVideoFade>,
}

/// A colour, 8 bits per channel.
pub type Rgb = [u8; 3];

/// A video fade of a cue or a queued clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipFade {
    /// ms of output time.
    pub duration_ms: i64,
    pub color: Rgb,
}

impl ClipFade {
    /// The fade a command gave, or why it is refused. `name` is the field.
    pub fn checked(fade: Option<&ReplayVideoFade>, name: &str) -> Result<Option<Self>, String> {
        let Some(f) = fade else {
            return Ok(None);
        };
        f.validate(name)?;
        Ok(Some(Self {
            duration_ms: f.duration_ms,
            color: rgb(f.color.as_deref()),
        }))
    }
}

/// The colour `text` (`#RRGGBB`) names; black without one.
pub fn rgb(text: Option<&str>) -> Rgb {
    let (r, g, b) = text.and_then(parse_hex_rgb).unwrap_or((0.0, 0.0, 0.0));
    [r, g, b].map(|c| (c * 255.0).round() as u8)
}

/// The whole output frames in `ms`, to the nearest.
pub fn frames_of_ms(ms: i64, on: u32, od: u32) -> i64 {
    (ms * on as i64 * 2 + od as i64 * 1000) / (od as i64 * 2000)
}

/// How the incoming picture covers the outgoing one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Blend {
    /// Its share of the picture, 0 to 1.
    Mix(f32),
    /// The share of the width it has taken, 0 to 1.
    Wipe(f32, ReplayWipeDirection),
}

/// One output frame of a transition or fade. The first picture is the
/// outgoing clip's (or the only one), the second the incoming clip's.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Composite {
    pub blend: Option<Blend>,
    /// The first picture is the incoming clip's: the outgoing one is gone.
    pub incoming: bool,
    /// Towards a colour by a share of 0 to 1: the transition's, then the
    /// list's own fade on top.
    pub tints: [Option<(Rgb, f32)>; 2],
}

/// A transition placed on the output's frames.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    kind: ReplayVideoTransitionType,
    pub start: i64,
    /// Where a `v_fade` is fully on its colour; else unused.
    middle: i64,
    pub end: i64,
    pub boundary: i64,
    color: Rgb,
    direction: ReplayWipeDirection,
}

/// The frames a transition may use around its boundary.
#[derive(Debug, Clone, Copy)]
pub struct Room {
    /// Frames of the incoming clip's media before its In.
    pub in_media: i64,
    /// Frames of the outgoing clip's media after its Out.
    pub out_media: i64,
    /// The first frame free of the transition before.
    pub not_before: i64,
    /// The end of the incoming clip.
    pub next_end: i64,
}

impl Window {
    /// The transition `spec` around `boundary`, the output frame on which the
    /// incoming clip starts; `None` for a cut, also one it is shortened to.
    pub fn new(
        spec: &ReplayVideoTransition,
        boundary: i64,
        room: Room,
        (on, od): (u32, u32),
    ) -> Option<Self> {
        use ReplayVideoTransitionType as Type;
        let len = frames_of_ms(spec.duration_ms, on, od);
        if len < 1 || spec.kind == Type::Cut {
            return None;
        }
        let s0 = match spec.alignment {
            ReplayTransitionAlignment::Centred => boundary - len / 2,
            ReplayTransitionAlignment::Start => boundary,
            ReplayTransitionAlignment::End => boundary - len,
        };
        let e0 = s0 + len;
        let lo = boundary - room.in_media.max(0);
        let hi = (boundary + room.out_media.max(0)).min(room.next_end);
        let floor = room.not_before;
        let (start, middle, end) = match spec.kind {
            Type::Cut => return None,
            Type::Mix | Type::Wipe => (s0.max(lo).max(floor), 0, e0.min(hi)),
            Type::FadeIn => (s0.max(lo).max(floor), 0, e0.min(room.next_end)),
            Type::FadeOut => (s0.max(floor), 0, e0.min(hi)),
            Type::VFade => {
                let low = lo.max(floor);
                if low > hi {
                    return None;
                }
                let m = (s0 + len / 2).clamp(low, hi);
                let start = s0.max(m - len / 2).max(floor);
                let end = e0.min(m + (len - len / 2)).min(room.next_end);
                if m - start < 1 || end - m < 1 {
                    return None;
                }
                (start, m, end)
            }
        };
        (end > start).then(|| Self {
            kind: spec.kind,
            start,
            middle,
            end,
            boundary,
            color: rgb(spec.color.as_deref()),
            direction: spec.direction,
        })
    }

    /// What output frame `k` is made of; `None` outside the transition.
    pub fn composite(&self, k: i64) -> Option<Composite> {
        use ReplayVideoTransitionType as Type;
        if k < self.start || k >= self.end {
            return None;
        }
        let (i, n) = ((k - self.start) as f32, (self.end - self.start) as f32);
        // Neither picture alone on the first or the last frame of a blend.
        let between = (i + 1.0) / (n + 1.0);
        let tinted = |incoming, amount| Composite {
            blend: None,
            incoming,
            tints: [Some((self.color, amount)), None],
        };
        Some(match self.kind {
            Type::Cut => return None,
            Type::Mix => Composite {
                blend: Some(Blend::Mix(between)),
                ..Default::default()
            },
            Type::Wipe => Composite {
                blend: Some(Blend::Wipe(between, self.direction)),
                ..Default::default()
            },
            // Starts on the colour.
            Type::FadeIn => tinted(true, 1.0 - i / n),
            // Ends on the colour.
            Type::FadeOut => tinted(false, (i + 1.0) / n),
            Type::VFade if k < self.middle => {
                tinted(false, (i + 1.0) / (self.middle - self.start) as f32)
            }
            Type::VFade => tinted(
                true,
                1.0 - (k - self.middle) as f32 / (self.end - self.middle) as f32,
            ),
        })
    }
}

/// A fade of the list itself over `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoFade {
    pub start: i64,
    pub end: i64,
    /// From the colour to the picture, else from the picture to the colour.
    pub rising: bool,
    pub color: Rgb,
}

impl VideoFade {
    /// How far towards the colour output frame `k` is; the first frame of a
    /// rising fade and the last of a falling one are the colour.
    pub fn tint(&self, k: i64) -> Option<(Rgb, f32)> {
        if k < self.start || k >= self.end {
            return None;
        }
        let n = (self.end - self.start) as f32;
        let amount = if self.rising {
            1.0 - (k - self.start) as f32 / n
        } else {
            (k - self.start + 1) as f32 / n
        };
        Some((self.color, amount))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ReplayTransitionAlignment as Align;
    use ReplayVideoTransitionType as Type;

    fn spec(kind: Type, duration_ms: i64, alignment: Align) -> ReplayVideoTransition {
        ReplayVideoTransition {
            kind,
            duration_ms,
            alignment,
            curve: Default::default(),
            color: None,
            direction: Default::default(),
        }
    }

    const ROOM: Room = Room {
        in_media: 100,
        out_media: 100,
        not_before: 0,
        next_end: 200,
    };

    fn span(w: Option<Window>) -> Option<(i64, i64)> {
        w.map(|w| (w.start, w.end))
    }

    #[test]
    fn a_400_ms_mix_is_10_frames_at_25_fps_and_20_at_50() {
        assert_eq!(frames_of_ms(400, 25, 1), 10);
        assert_eq!(frames_of_ms(400, 50, 1), 20);
        assert_eq!(frames_of_ms(19, 25, 1), 0);
        assert_eq!(frames_of_ms(20, 25, 1), 1);
    }

    #[test]
    fn the_three_alignments_place_the_window() {
        for (align, want) in [
            (Align::Centred, (45, 55)),
            (Align::Start, (50, 60)),
            (Align::End, (40, 50)),
        ] {
            let w = Window::new(&spec(Type::Mix, 400, align), 50, ROOM, (25, 1));
            assert_eq!(span(w), Some(want), "{align:?}");
        }
    }

    #[test]
    fn a_window_is_shortened_to_the_media_and_is_a_cut_without_any() {
        let mix = spec(Type::Mix, 400, Align::Centred);
        let short = Room {
            in_media: 2,
            out_media: 3,
            ..ROOM
        };
        assert_eq!(span(Window::new(&mix, 50, short, (25, 1))), Some((48, 53)));
        let none = Room {
            in_media: 0,
            out_media: 0,
            ..ROOM
        };
        assert_eq!(Window::new(&mix, 50, none, (25, 1)), None);
        let cut = spec(Type::Cut, 400, Align::Centred);
        assert_eq!(Window::new(&cut, 50, ROOM, (25, 1)), None);
    }

    #[test]
    fn a_window_waits_for_the_one_before_and_ends_with_its_clip() {
        let mix = spec(Type::Mix, 2000, Align::Centred);
        let room = Room {
            not_before: 48,
            next_end: 55,
            ..ROOM
        };
        assert_eq!(span(Window::new(&mix, 50, room, (25, 1))), Some((48, 55)));
    }

    #[test]
    fn a_mix_changes_by_the_same_amount_in_every_frame() {
        let spec = spec(Type::Mix, 400, Align::Centred);
        let w = Window::new(&spec, 50, ROOM, (25, 1)).unwrap();
        let shares: Vec<f32> = (45..55)
            .map(|k| match w.composite(k).unwrap().blend {
                Some(Blend::Mix(t)) => t,
                other => panic!("{other:?}"),
            })
            .collect();
        for pair in shares.windows(2) {
            assert!((pair[1] - pair[0] - 1.0 / 11.0).abs() < 1e-6, "{shares:?}");
        }
        assert_eq!(w.composite(44), None);
        assert_eq!(w.composite(55), None);
    }

    #[test]
    fn a_v_fade_is_on_its_colour_on_both_sides_of_the_middle() {
        let spec = spec(Type::VFade, 400, Align::Centred);
        let w = Window::new(&spec, 50, ROOM, (25, 1)).unwrap();
        let at = |k| {
            let c = w.composite(k).unwrap();
            (c.incoming, c.tints[0].unwrap().1)
        };
        assert_eq!(at(49), (false, 1.0));
        assert_eq!(at(50), (true, 1.0));
        assert_eq!(at(45), (false, 0.2));
        assert_eq!(at(54), (true, 1.0 - 4.0 / 5.0));
    }
}
