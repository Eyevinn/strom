//! The real-time video transitions, tick by tick without a clock: clip A
//! (number 0, a cue) plays [0 s, 2 s), then the queued clip B (number 1)
//! [10 s, 12 s), from running time 0, at 25 ticks a second unless a test
//! says otherwise. Each picture carries its source and frame number.

use super::*;
use crate::blocks::builtin::mediaplayer::replay::audio;
use crate::blocks::builtin::mediaplayer::replay::timeline::Region;
use crate::blocks::builtin::mediaplayer::replay::video_transition::ClipFade;
use std::collections::BTreeMap;
use strom_types::replay::{ReplayVideoTransition, ReplayVideoTransitionType as Type};

const S: i64 = 1_000_000_000;
/// The source frame period.
const FRAME: i64 = 40_000_000;
/// Ticks in each clip at 25 fps and 1x.
const CLIP: i64 = 50;

fn region(start: i64, fade_in: Option<ClipFade>, fade_out: Option<ClipFade>) -> Region {
    Region {
        start,
        end: start + 2 * S,
        end_action: EndAction::Freeze,
        tracks: None,
        fade_in_ms: 0,
        fade_out_ms: 0,
        video_fade_in: fade_in,
        video_fade_out: fade_out,
    }
}

fn item(kind: Type, seq: u64, speed: f64) -> Arc<QueueItem> {
    Arc::new(QueueItem {
        seq,
        start: 10 * S,
        end: 12 * S,
        speed,
        end_action: EndAction::Freeze,
        client_ref: None,
        source: None,
        tracks: None,
        transition: None,
        fade_out_ms: 0,
        video_transition: Some(ReplayVideoTransition {
            kind,
            duration_ms: 400,
            alignment: Default::default(),
            curve: Default::default(),
            color: None,
            direction: Default::default(),
        }),
        video_fade_out: None,
    })
}

/// Pictures of source `id` around `at`.
fn edge(id: u8, at: i64) -> Edge {
    gst::init().unwrap();
    let frames: BTreeMap<i64, gst::Buffer> = (at / FRAME - 30..at / FRAME + 30)
        .map(|n| {
            (
                n * FRAME,
                gst::Buffer::from_mut_slice(vec![id, n.rem_euclid(251) as u8]),
            )
        })
        .collect();
    let caps = gst_video::VideoInfo::builder(gst_video::VideoFormat::Nv12, 16, 8)
        .build()
        .unwrap()
        .to_caps()
        .unwrap();
    Edge {
        pictures: Pictures {
            frames,
            recorded: vec![(0, audio::sample_of(20 * S))],
            caps: Some(caps),
        },
        at,
    }
}

fn source_frame(b: &gst::Buffer) -> (u8, u8) {
    let map = b.map_readable().unwrap();
    (map[0], map[1])
}

/// The frame counted from the boundary, what it is made of, and the other
/// picture's source and number.
type Made = (i64, Composite, Option<(u8, u8)>);

/// Play A then B at `rate` ticks a second.
struct Play {
    rate: u32,
    next: Arc<QueueItem>,
    shaper: LiveShaper,
}

impl Play {
    fn new(kind: Type, rate: u32, speed: f64) -> Self {
        Self {
            rate,
            next: item(kind, 1, speed),
            shaper: LiveShaper::default(),
        }
    }

    /// The tick where play is `n` ticks from the boundary, at running time
    /// `n` ticks plus `late` after it.
    fn tick(&self, n: i64, late: i64) -> VideoTick {
        let period = S / self.rate as i64;
        let boundary_rt = 2 * S;
        let rt = boundary_rt + n * period + late;
        let (seq, tai, region, next, ends_at) = if n < 0 {
            (
                0,
                2 * S + n * period,
                region(0, None, None),
                Some(Arc::clone(&self.next)),
                Some(boundary_rt + late),
            )
        } else {
            let speed = self.next.speed;
            (
                self.next.seq,
                10 * S + (speed * (n * period) as f64) as i64,
                region(10 * S, None, None),
                None,
                Some(boundary_rt + late + (2.0 * S as f64 / speed) as i64),
            )
        };
        VideoTick {
            rt,
            rate: (self.rate, 1),
            tai,
            speed: if n < 0 { 1.0 } else { self.next.speed },
            seq,
            switching: false,
            has_picture: true,
            line: AudioLine {
                region: Some(region),
                next,
                out: Some(region.end),
                ends_at,
            },
        }
    }

    /// Take tick `t`, planning first as the player does.
    fn take(&mut self, t: &VideoTick) -> Shape {
        if let Some(need) = self.shaper.need(t) {
            let (a, b) = (edge(1, need.end_tai), edge(2, need.next.start));
            self.shaper.plan(t, &need, &a, &b);
        }
        self.shaper.tick(t)
    }

    /// Every tick of both clips.
    fn all(&mut self) -> Vec<Made> {
        let clip = 2 * self.rate as i64;
        (-clip..clip)
            .map(|n| {
                let t = self.tick(n, 0);
                let s = self.take(&t);
                (n, s.op, s.other.as_ref().map(source_frame))
            })
            .collect()
    }
}

/// What an export makes of the same boundary: the same window, on its own
/// frame numbers.
fn offline(kind: Type, rate: u32) -> Window {
    let clip = 2 * rate as i64;
    let room = Room {
        in_media: 100,
        out_media: 100,
        not_before: 0,
        next_end: 2 * clip,
    };
    let spec = item(kind, 1, 1.0).video_transition.clone().unwrap();
    Window::new(&spec, clip, room, (rate, 1)).unwrap()
}

#[test]
fn real_time_makes_the_frames_an_export_makes() {
    for (kind, rate, len) in [
        (Type::Mix, 25, 10),
        (Type::Wipe, 25, 10),
        (Type::VFade, 25, 10),
        (Type::FadeIn, 25, 10),
        (Type::FadeOut, 25, 10),
        (Type::Mix, 50, 20),
    ] {
        let frames = Play::new(kind, rate, 1.0).all();
        let window = offline(kind, rate);
        let clip = 2 * rate as i64;
        for (n, op, _) in &frames {
            let want = window.composite(n + clip).unwrap_or_default();
            assert_eq!(*op, want, "{kind:?} at {rate} fps, frame {n}");
        }
        let changed = frames
            .iter()
            .filter(|f| f.1 != Composite::default())
            .count();
        assert_eq!(changed, len, "{kind:?} at {rate} fps");
    }
}

#[test]
fn the_other_picture_runs_on_past_the_out_and_up_to_the_in() {
    let frames = Play::new(Type::Mix, 25, 0.5).all();
    let other = |n: i64| frames[(n + CLIP) as usize].2;
    let number = |t: i64| (t / FRAME).rem_euclid(251) as u8;
    // Before the boundary: B's pictures before its in, at its 0.5x.
    assert_eq!(other(-4), Some((2, number(10 * S - 2 * FRAME))));
    assert_eq!(other(-1), Some((2, number(10 * S - FRAME))));
    // From it on: A's past its out, at 1x.
    assert_eq!(other(0), Some((1, number(2 * S))));
    assert_eq!(other(4), Some((1, number(2 * S + 4 * FRAME))));
    assert_eq!(other(5), None);
}

#[test]
fn a_pause_holds_the_picture_and_play_goes_on_from_it() {
    let mut play = Play::new(Type::Mix, 25, 1.0);
    let straight = Play::new(Type::Mix, 25, 1.0).all();
    let at = |n: i64| straight[(n + CLIP) as usize].1;
    for n in -20..=-3 {
        let t = play.tick(n, 0);
        play.take(&t);
    }
    // Paused at frame -3 for 25 ticks.
    for k in 1..25 {
        let mut t = play.tick(-3, 0);
        t.rt += k * FRAME;
        t.speed = 0.0;
        t.line.ends_at = None;
        assert_eq!(play.take(&t).op, at(-3), "paused tick {k}");
    }
    // Play: the boundary is a second later in running time.
    for n in -2..8 {
        let t = play.tick(n, S);
        assert_eq!(play.take(&t).op, at(n), "frame {n}");
    }
}

#[test]
fn a_seek_a_new_cue_or_a_removed_clip_ends_the_transition_with_a_cut() {
    let cut = |change: &dyn Fn(&mut VideoTick)| {
        let mut play = Play::new(Type::Mix, 25, 1.0);
        let t = play.tick(-3, 0);
        assert!(play.take(&t).op.blend.is_some());
        let mut t = play.tick(-2, 0);
        change(&mut t);
        play.shaper.tick(&t).op
    };
    assert_eq!(cut(&|t| t.tai -= S), Composite::default(), "seek");
    assert_eq!(
        cut(&|t| t.line.next = None),
        Composite::default(),
        "removed"
    );
    assert_eq!(
        cut(&|t| t.line.region = Some(region(S / 2, None, None))),
        Composite::default(),
        "new cue"
    );
    // The same clip and transition queued in its place goes on.
    let same = cut(&|t| t.line.next = Some(item(Type::Mix, 7, 1.0)));
    assert!(same.blend.is_some(), "replaced by the same: {same:?}");
}

#[test]
fn an_incoming_clip_without_a_picture_is_a_cut() {
    let mut play = Play::new(Type::Mix, 25, 1.0);
    let t = play.tick(-3, 0);
    play.take(&t);
    let mut t = play.tick(0, 0);
    t.has_picture = false;
    assert_eq!(play.take(&t).op, Composite::default());
}

/// A tick of a cue alone, `[0, 2 s)`, at frame `n` of it.
fn cue_tick(n: i64, rt: i64, speed: f64, r: Region) -> VideoTick {
    let tai = (n * FRAME).min(r.end - 1);
    VideoTick {
        rt,
        rate: (25, 1),
        tai,
        speed,
        seq: 0,
        switching: false,
        has_picture: true,
        line: AudioLine {
            region: Some(r),
            next: None,
            out: Some(r.end),
            ends_at: (speed > 0.0 && n < CLIP).then(|| rt + (CLIP - n) * FRAME),
        },
    }
}

#[test]
fn a_cued_clip_shows_its_picture_and_fades_in_once_it_plays() {
    let fade = ClipFade {
        duration_ms: 400,
        color: [0; 3],
    };
    let r = region(0, Some(fade), None);
    let mut shaper = LiveShaper::default();
    assert_eq!(
        shaper.tick(&cue_tick(0, 0, 0.0, r)).op,
        Composite::default()
    );
    let amounts: Vec<f32> = (0..12)
        .map(|n| {
            let op = shaper.tick(&cue_tick(n, S + n * FRAME, 1.0, r)).op;
            op.tints[1].map_or(0.0, |t| t.1)
        })
        .collect();
    assert_eq!(amounts[0], 1.0, "{amounts:?}");
    assert!(amounts[..10].windows(2).all(|w| w[1] < w[0]), "{amounts:?}");
    assert_eq!(&amounts[10..], &[0.0, 0.0]);
}

#[test]
fn the_colour_of_a_fade_out_is_held_at_the_out() {
    let fade = ClipFade {
        duration_ms: 400,
        color: [255; 3],
    };
    let r = region(0, None, Some(fade));
    let mut shaper = LiveShaper::default();
    let mut amount = |n, rt, speed| {
        let op = shaper.tick(&cue_tick(n, rt, speed, r)).op;
        op.tints[1].map_or(0.0, |t| t.1)
    };
    let playing: Vec<f32> = (30..CLIP).map(|n| amount(n, n * FRAME, 1.0)).collect();
    assert_eq!(&playing[..10], &[0.0; 10], "before the fade");
    assert!(playing[10..].windows(2).all(|w| w[1] > w[0]), "{playing:?}");
    assert_eq!(playing.last(), Some(&1.0));
    for n in CLIP..CLIP + 10 {
        assert_eq!(amount(n, n * FRAME, 0.0), 1.0, "held, tick {n}");
    }
    let mut queued = cue_tick(CLIP + 10, (CLIP + 10) * FRAME, 0.0, r);
    queued.line.next = Some(item(Type::Cut, 1, 1.0));
    let op = shaper.tick(&queued).op;
    assert_eq!(
        op.tints[1].map(|t| t.1),
        Some(1.0),
        "held with a clip queued"
    );
}
