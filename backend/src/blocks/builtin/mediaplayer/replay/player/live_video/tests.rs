//! The real-time video transitions, tick by tick without a clock: clip A
//! (number 0, a cue) plays [0 s, 2 s), then the queued clip B (number 1)
//! [10 s, 12 s), from running time 0, at 25 ticks a second unless a test
//! says otherwise. Each picture carries its source and frame number.

use super::*;
use crate::blocks::builtin::mediaplayer::replay::audio;
use crate::blocks::builtin::mediaplayer::replay::decode::PipelineThreads;
use crate::blocks::builtin::mediaplayer::replay::player::release::Counted;
use crate::blocks::builtin::mediaplayer::replay::player::video::tests::write_fast_source;
use crate::blocks::builtin::mediaplayer::replay::player::video::Account;
use crate::blocks::builtin::mediaplayer::replay::source::{self, SourceSpec};
use crate::blocks::builtin::mediaplayer::replay::timeline::{
    get_or_create, parse_command, tick_rt, PlayerConfig, PlayerStats, Region, ReplayTimeline,
};
use crate::blocks::builtin::mediaplayer::replay::video_transition::ClipFade;
use crate::client_auth::AuthMethod;
use serde_json::json;
use std::collections::BTreeMap;
use strom_types::replay::{
    ReplayTransitionAlignment as Align, ReplayVideoTransition, ReplayVideoTransitionType as Type,
    REPLAY_FEATURES,
};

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

fn caps_of(format: gst_video::VideoFormat, width: u32, height: u32) -> gst::Caps {
    gst_video::VideoInfo::builder(format, width, height)
        .build()
        .unwrap()
        .to_caps()
        .unwrap()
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
    let caps = caps_of(gst_video::VideoFormat::Nv12, 16, 8);
    let first = (at / FRAME - 30) * FRAME;
    Edge {
        pictures: Pictures {
            frames,
            recorded: vec![(0, audio::sample_of(20 * S))],
            layouts: BTreeMap::from([(first, caps)]),
            account: None,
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
fn offline(spec: &ReplayVideoTransition, rate: u32) -> Window {
    let clip = 2 * rate as i64;
    let room = Room {
        in_media: 100,
        out_media: 100,
        not_before: 0,
        next_end: 2 * clip,
    };
    Window::new(spec, clip, room, (rate, 1)).unwrap()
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
        for alignment in [Align::Centred, Align::Start, Align::End] {
            let mut play = Play::new(kind, rate, 1.0);
            let spec = Arc::make_mut(&mut play.next)
                .video_transition
                .as_mut()
                .unwrap();
            spec.alignment = alignment;
            spec.color = Some("#3366ff".into());
            let window = offline(spec, rate);
            let frames = play.all();
            let clip = 2 * rate as i64;
            for (n, op, _) in &frames {
                let want = window.composite(n + clip).unwrap_or_default();
                assert_eq!(*op, want, "{kind:?} {alignment:?} at {rate} fps, frame {n}");
            }
            let changed = frames
                .iter()
                .filter(|f| f.1 != Composite::default())
                .count();
            assert_eq!(changed, len, "{kind:?} {alignment:?} at {rate} fps");
        }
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

/// Between two picture sizes the outgoing one is held until the transition
/// has ended. A picture of another format is a cut, also one that only the
/// outgoing clip has past its out, after pictures that fit.
#[test]
fn a_transition_holds_the_outgoing_size_and_another_format_is_a_cut() {
    use gst_video::VideoFormat::{Nv12, I420};
    gst::init().unwrap();
    let small = caps_of(Nv12, 16, 8);
    let big = caps_of(Nv12, 32, 16);
    let other_format = caps_of(I420, 32, 16);
    // Plan with `past_out` for the outgoing pictures from its out on and
    // `incoming` for the incoming ones.
    let planned = |past_out: &gst::Caps, incoming: &gst::Caps| {
        let mut play = Play::new(Type::Mix, 25, 1.0);
        let t = play.tick(-3, 0);
        let need = play.shaper.need(&t).unwrap();
        let mut a = edge(1, need.end_tai);
        a.pictures.layouts.insert(a.at, past_out.clone());
        let mut b = edge(2, need.next.start);
        for caps in b.pictures.layouts.values_mut() {
            *caps = incoming.clone();
        }
        play.shaper.plan(&t, &need, &a, &b);
        play
    };
    let mut play = planned(&small, &big);
    let t = play.tick(-3, 0);
    let shape = play.shaper.tick(&t);
    assert!(shape.op.blend.is_some());
    assert_eq!(shape.held, Some(small.clone()));
    assert_eq!(shape.other_caps, Some(big.clone()));
    let held: Vec<bool> = (-2..=10)
        .map(|n| {
            let t = play.tick(n, 0);
            play.shaper.tick(&t).held.is_some()
        })
        .collect();
    // From frame -2: still held after the boundary, let go after the end.
    assert!(held[..4].iter().all(|h| *h), "{held:?}");
    assert!(!held[12], "{held:?}");
    for (past_out, incoming) in [(&small, &other_format), (&other_format, &small)] {
        let play = planned(past_out, incoming);
        assert!(play.shaper.joins.is_empty(), "{past_out} {incoming}");
    }
}

#[test]
fn features_list_video_transitions() {
    assert!(REPLAY_FEATURES.contains(&"video_transitions"));
}

/// Where the cue of a [`Group`] starts.
const BASE: i64 = 1_800_000_000_000_000_000;
const RED: [u8; 3] = [255, 0, 0];
const WHITE: [u8; 3] = [255; 3];
const BLACK: [u8; 3] = [0; 3];

/// A group of one camera on the real timeline: its commands are parsed and
/// applied, and each tick reads the cursor and the line as the player does.
struct Group {
    tl: Arc<ReplayTimeline>,
    camera: Arc<PlayerStats>,
    shaper: LiveShaper,
    rate: u32,
    /// The recording there is before an incoming clip's in, and after an
    /// outgoing clip's out.
    before: i64,
    after: i64,
    /// The clip whose pictures were asked for on the tick before.
    asked: Option<u64>,
}

impl Group {
    fn new(rate: u32) -> Self {
        gst::init().unwrap();
        let tl = get_or_create(uuid::Uuid::new_v4(), "g");
        let camera = Arc::new(PlayerStats::with_config("cam", PlayerConfig::default()));
        camera.start_tai.store(BASE, Ordering::Relaxed);
        camera.end_tai.store(BASE + 60 * S, Ordering::Relaxed);
        camera.init_grid(rate, 1, BASE);
        tl.register_player(&camera);
        Self {
            tl,
            camera,
            shaper: LiveShaper::default(),
            rate,
            before: 10 * S,
            after: 10 * S,
            asked: None,
        }
    }

    /// Apply a command on tick `k`.
    fn cmd(&self, k: i64, command: serde_json::Value) {
        let request = parse_command(command).unwrap();
        self.tl
            .apply_req_at(request, tick_rt(k, self.rate, 1))
            .unwrap();
    }

    /// `cue` of `[0, 2 s)` from [`BASE`], with `more` fields.
    fn cue(&self, more: serde_json::Value) {
        let mut command = json!({"cmd": "cue", "in": {"t": BASE.to_string()},
            "out": {"t": (BASE + 2 * S).to_string()}});
        merge(&mut command, more);
        self.cmd(0, command);
    }

    /// `cue_next` of `[from, from + len)` after [`BASE`], with `more` fields.
    fn cue_next(&self, from: i64, len: i64, more: serde_json::Value) {
        let mut command = json!({"cmd": "cue_next", "in": {"t": (BASE + from).to_string()},
            "out": {"t": (BASE + from + len).to_string()}});
        merge(&mut command, more);
        self.cmd(0, command);
    }

    fn video_tick(&self, k: i64) -> VideoTick {
        let rt = tick_rt(k, self.rate, 1);
        let (tai, seq, speed, _) = self.tl.cursor_tick(rt).unwrap();
        VideoTick {
            rt,
            rate: (self.rate, 1),
            tai,
            speed,
            seq,
            switching: false,
            has_picture: true,
            line: self.tl.audio_line(rt).unwrap(),
        }
    }

    /// Tick `k`: the clip playing and what its picture is made of. The
    /// pictures a transition asks for come on the next tick, as from the
    /// player's thread.
    fn tick(&mut self, k: i64) -> (u64, Composite) {
        let t = self.video_tick(k);
        let need = self.shaper.need(&t);
        let seq = need.as_ref().map(|n| n.next.seq);
        if let Some(need) = need.filter(|n| self.asked == Some(n.next.seq)) {
            let a = recorded(1, need.end_tai, 10 * S, self.after);
            let b = recorded(2, need.next.start, self.before, 10 * S);
            self.shaper.plan(&t, &need, &a, &b);
        }
        self.asked = seq;
        (t.seq, self.shaper.tick(&t).op)
    }

    fn run(&mut self, ticks: std::ops::Range<i64>) -> Vec<(i64, u64, Composite)> {
        ticks
            .map(|k| {
                let (seq, op) = self.tick(k);
                (k, seq, op)
            })
            .collect()
    }
}

/// Add the fields of the object `more` to `command`.
fn merge(command: &mut serde_json::Value, more: serde_json::Value) {
    let more = more.as_object().unwrap().clone();
    command.as_object_mut().unwrap().extend(more);
}

/// Pictures around `at` with `before` and `after` of recording there.
fn recorded(id: u8, at: i64, before: i64, after: i64) -> Edge {
    let mut e = edge(id, at);
    e.pictures.recorded = vec![(audio::sample_of(at - before), audio::sample_of(at + after))];
    e
}

/// The ticks among `ticks` whose picture is not the clip's own.
fn changed(ticks: &[(i64, u64, Composite)]) -> Vec<i64> {
    ticks
        .iter()
        .filter(|t| t.2 != Composite::default())
        .map(|t| t.0)
        .collect()
}

#[test]
fn the_fades_of_a_cue_command_start_and_end_on_their_colours() {
    let mut group = Group::new(25);
    group.cue(json!({
        "video_fade_in": {"duration_ms": 500, "color": "#ff0000"},
        "video_fade_out": {"duration_ms": 500},
    }));
    // Cued and waiting: its own picture.
    assert_eq!(changed(&group.run(0..10)), Vec::<i64>::new());
    group.cmd(10, json!({"cmd": "play"}));
    // 50 ticks of the clip from tick 10, then held at its out.
    let tints: Vec<_> = group.run(10..70).iter().map(|t| t.2.tints[1]).collect();
    let at = |k: i64| tints[(k - 10) as usize];
    // 500 ms is 13 frames.
    assert_eq!(at(10), Some((RED, 1.0)));
    for k in 11..23 {
        let (color, amount) = at(k).unwrap();
        assert_eq!(color, RED, "tick {k}");
        assert!(amount < at(k - 1).unwrap().1, "tick {k}: {tints:?}");
    }
    for k in 23..47 {
        assert_eq!(at(k), None, "tick {k}");
    }
    for k in 48..60 {
        let (color, amount) = at(k).unwrap();
        assert_eq!(color, BLACK, "tick {k}");
        assert!(amount > at(k - 1).unwrap().1, "tick {k}: {tints:?}");
    }
    for k in 59..70 {
        assert_eq!(at(k), Some((BLACK, 1.0)), "tick {k}");
    }
}

#[test]
fn a_fade_out_with_a_clip_queued_behind_is_not_seen() {
    let mut group = Group::new(25);
    group.cue(json!({"video_fade_out": {"duration_ms": 500}}));
    group.cue_next(10 * S, 2 * S, json!({}));
    group.cmd(10, json!({"cmd": "play"}));
    let ticks = group.run(10..115);
    assert_eq!(ticks.last().unwrap().1, 1, "the queued clip played");
    assert_eq!(changed(&ticks), Vec::<i64>::new());
}

#[test]
fn a_white_transition_and_a_black_fade_out_on_the_last_clip_end_on_black() {
    let mut group = Group::new(25);
    group.cue(json!({}));
    group.cue_next(
        10 * S,
        2 * S,
        json!({
            "video_transition": {"type": "v_fade", "duration_ms": 800, "color": "#ffffff"},
            "video_fade_out": {"duration_ms": 500},
        }),
    );
    group.cmd(10, json!({"cmd": "play"}));
    let ticks = group.run(10..120);
    assert!(
        ticks.iter().any(|t| t.2.tints[0] == Some((WHITE, 1.0))),
        "no white"
    );
    // The queued clip's last tick is 109; the colour is held from there.
    for (k, seq, op) in ticks.iter().filter(|t| t.0 >= 109) {
        assert_eq!(*seq, 1, "tick {k}");
        assert_eq!(op.tints[1], Some((BLACK, 1.0)), "tick {k}");
    }
}

#[test]
fn short_media_shortens_a_transition_and_none_is_a_cut() {
    for (media, frames) in [(10 * S, 10), (2 * FRAME, 4), (0, 0)] {
        let mut group = Group::new(25);
        group.before = media;
        group.after = media;
        group.cue(json!({}));
        group.cue_next(
            10 * S,
            2 * S,
            json!({"video_transition": {"type": "mix", "duration_ms": 400}}),
        );
        group.cmd(10, json!({"cmd": "play"}));
        let ticks = group.run(10..115);
        assert_eq!(changed(&ticks).len(), frames, "{media} ns of media");
    }
}

#[test]
fn the_transitions_of_a_short_clip_do_not_overlap() {
    let mix = json!({"video_transition": {"type": "mix", "duration_ms": 800}});
    let mut group = Group::new(25);
    group.cue(json!({}));
    // 10 frames, between two mixes of 20.
    group.cue_next(10 * S, 10 * FRAME, mix.clone());
    group.cue_next(20 * S, 2 * S, mix);
    group.cmd(10, json!({"cmd": "play"}));
    let ticks = group.run(10..100);
    // The first mix takes the whole short clip (ticks 60 to 69), so the
    // second begins only with its own clip.
    assert_eq!(changed(&ticks), (50..80).collect::<Vec<_>>());
    let (_, seq, op) = ticks[(70 - 10) as usize];
    assert_eq!(seq, 2);
    assert_eq!(op.blend, Some(Blend::Mix(1.0 / 11.0)));
}

#[test]
fn a_400_ms_mix_between_a_1x_and_a_half_speed_clip_has_its_frames() {
    for (rate, frames) in [(25, 10), (50, 20)] {
        for (first, second) in [(1.0, 0.5), (0.5, 1.0)] {
            let mut group = Group::new(rate);
            group.cue(json!({}));
            group.cue_next(
                10 * S,
                2 * S,
                json!({"speed": second,
                    "video_transition": {"type": "mix", "duration_ms": 400}}),
            );
            group.cmd(10, json!({"cmd": "play", "speed": first}));
            let ticks = group.run(10..10 + 7 * rate as i64);
            let boundary = ticks.iter().find(|t| t.1 == 1).unwrap().0;
            let half = frames / 2;
            assert_eq!(
                changed(&ticks),
                (boundary - half..boundary + half).collect::<Vec<_>>(),
                "{first}x to {second}x at {rate} fps"
            );
        }
    }
}

/// What the player's thread would answer `request` with, already there.
fn answer(request: &mut Request) {
    let (tx, rx) = mpsc::sync_channel(1);
    let need = &request.need;
    let _ = tx.send(Some(Read {
        outgoing: recorded(1, need.end_tai, 10 * S, 10 * S),
        incoming: recorded(2, need.next.start, 10 * S, 10 * S),
        gl: None,
        fitter: None,
    }));
    request.reading = Some(rx);
}

#[test]
fn a_speed_ramp_reads_the_pictures_of_a_transition_once() {
    let group = Group::new(25);
    group.cue(json!({}));
    group.cue_next(
        10 * S,
        2 * S,
        json!({"video_transition": {"type": "mix", "duration_ms": 400}}),
    );
    group.cmd(10, json!({"cmd": "play"}));
    // 1x to 0.5x over ticks 10 to 35; the cue's out is reached after tick 97.
    group.cmd(10, json!({"cmd": "ramp", "to": 0.5, "duration_ms": 1000}));
    let mut video = LiveVideo::default();
    let mut asked = 0;
    for k in 10..60 {
        let t = group.video_tick(k);
        video.plan_ahead(
            &t,
            &group.camera,
            &AtomicUsize::new(0),
            || Some("cam".into()),
            |_, request| {
                asked += 1;
                answer(request);
            },
        );
        video.shaper.tick(&t);
        if k <= 35 {
            assert!(video.shaper.joins.is_empty(), "planned on the ramp, {k}");
        }
    }
    assert_eq!(asked, 1, "reads");
    assert_eq!(video.shaper.joins.len(), 1, "not planned after the ramp");
}

/// A read for `request` whose pictures were thinned, with those of source
/// `id` as the outgoing ones.
fn thinned_read(request: &Request, id: u8) -> Read {
    let need = &request.need;
    let side = |id: u8, at: i64| {
        let mut e = recorded(id, at, 10 * S, 10 * S);
        e.pictures.account = Some(Arc::new(Account {
            decoded: 4 * e.pictures.frames.len(),
            kept: e.pictures.frames.len(),
            bytes: 0,
            decoders: 1,
            held: Arc::default(),
        }));
        e
    };
    Read {
        outgoing: side(id, need.end_tai),
        incoming: side(2, need.next.start),
        gl: None,
        fitter: None,
    }
}

/// The source of the outgoing pictures of each transition planned.
fn planned_with(video: &LiveVideo) -> Vec<u8> {
    video
        .shaper
        .joins
        .iter()
        .filter_map(|j| j.outgoing.pictures.frames.values().next())
        .map(|b| source_frame(b).0)
        .collect()
}

/// A speed change after the pictures were asked for: the read at the new
/// speed is waited for until the transition must be planned, and only without
/// it are the pictures there planned with (#1879).
#[test]
fn a_speed_change_waits_for_the_pictures_read_at_the_new_speed() {
    for answered in [true, false] {
        let group = Group::new(25);
        group.cue(json!({}));
        group.cue_next(
            10 * S,
            2 * S,
            json!({"video_transition": {"type": "mix", "duration_ms": 400}}),
        );
        group.cmd(10, json!({"cmd": "play"}));
        let mut video = LiveVideo::default();
        let mut asked = 0;
        let mut second = None;
        // The boundary is about tick 72, and the plan is due from tick 57.
        for k in 10..=60 {
            if k == 11 {
                // The first pictures, read for 1x, are in on this tick.
                group.cmd(11, json!({"cmd": "speed", "speed": 0.8}));
            }
            if k == 30 && answered {
                let (tx, read): (mpsc::SyncSender<_>, _) = second.take().expect("not read again");
                let _ = tx.send(Some(read));
            }
            let t = group.video_tick(k);
            video.plan_ahead(
                &t,
                &group.camera,
                &AtomicUsize::new(0),
                || Some("cam".into()),
                |_, request| {
                    asked += 1;
                    let (tx, rx) = mpsc::sync_channel(1);
                    if asked == 1 {
                        let _ = tx.send(Some(thinned_read(request, 1)));
                    } else {
                        second = Some((tx, thinned_read(request, 3)));
                    }
                    request.reading = Some(rx);
                },
            );
            video.shaper.tick(&t);
            if k < 30 {
                assert!(planned_with(&video).is_empty(), "old pictures, tick {k}");
            }
        }
        assert_eq!(asked, 2, "reads");
        let want = if answered { 3 } else { 1 };
        assert_eq!(planned_with(&video), [want], "answered: {answered}");
    }
}

/// Thinned pictures are not read again while the speed changes, only once it
/// is steady, and the transition is planned with that read (#1879).
#[test]
fn a_speed_ramp_reads_thinned_pictures_again_once_it_is_over() {
    let group = Group::new(25);
    group.cue(json!({}));
    group.cue_next(
        10 * S,
        2 * S,
        json!({"video_transition": {"type": "mix", "duration_ms": 400}}),
    );
    group.cmd(10, json!({"cmd": "play"}));
    // 1x to 0.5x over ticks 10 to 35.
    group.cmd(10, json!({"cmd": "ramp", "to": 0.5, "duration_ms": 1000}));
    let mut video = LiveVideo::default();
    let mut asked = 0;
    for k in 10..60 {
        let t = group.video_tick(k);
        video.plan_ahead(
            &t,
            &group.camera,
            &AtomicUsize::new(0),
            || Some("cam".into()),
            |_, request| {
                asked += 1;
                let (tx, rx) = mpsc::sync_channel(1);
                let id = if asked == 1 { 1 } else { 3 };
                let _ = tx.send(Some(thinned_read(request, id)));
                request.reading = Some(rx);
            },
        );
        video.shaper.tick(&t);
        if k <= 35 {
            assert!(asked <= 1, "read again on the ramp, tick {k}");
        }
    }
    assert_eq!(asked, 2, "reads");
    assert_eq!(planned_with(&video), [3], "not planned with the new read");
}

#[test]
fn a_request_given_up_tells_its_thread() {
    let group = Group::new(25);
    group.cue(json!({}));
    group.cue_next(
        10 * S,
        2 * S,
        json!({"video_transition": {"type": "mix", "duration_ms": 400}}),
    );
    group.cmd(10, json!({"cmd": "play"}));
    let mut video = LiveVideo::default();
    let mut flag = None;
    let t = group.video_tick(20);
    video.plan_ahead(
        &t,
        &group.camera,
        &AtomicUsize::new(0),
        || Some("cam".into()),
        |_, request| flag = Some(Arc::clone(&request.given_up)),
    );
    let flag = flag.expect("nothing asked");
    assert!(!flag.load(Ordering::Relaxed));
    group.cmd(21, json!({"cmd": "clear_queue"}));
    let t = group.video_tick(21);
    video.plan_ahead(
        &t,
        &group.camera,
        &AtomicUsize::new(0),
        || Some("cam".into()),
        |_, _| {},
    );
    assert!(flag.load(Ordering::Relaxed));
    // Play left it: nothing was late.
    assert_eq!(transitions_given_up(&group), 0);
}

/// `transitions_given_up` as the diagnostics route serves it.
fn transitions_given_up(group: &Group) -> u64 {
    group.tl.diagnostics().angles[0].transitions_given_up
}

/// The give-up line says where the read was (#1936): the first read answers
/// nothing, the next is still under way when the boundary comes. It is a
/// warning that names the clip, and it is counted (#2107).
#[test]
fn a_transition_given_up_says_where_its_read_was() {
    let group = Group::new(25);
    group.cue(json!({}));
    group.cue_next(
        10 * S,
        2 * S,
        json!({"client_ref": "clip-b",
            "video_transition": {"type": "mix", "duration_ms": 400}}),
    );
    group.cmd(10, json!({"cmd": "play"}));
    let mut video = LiveVideo::default();
    let mut asked = 0;
    // Held, so that the second read never answers.
    let mut under_way = None;
    let (logs, _guard) = crate::redact::test_logs::capture();
    // The boundary is at tick 60.
    for k in 10..=62 {
        let t = group.video_tick(k);
        video.plan_ahead(
            &t,
            &group.camera,
            &AtomicUsize::new(0),
            || Some("cam".into()),
            |_, request| {
                asked += 1;
                let (tx, rx) = mpsc::sync_channel(1);
                if asked == 1 {
                    let _ = tx.send(None);
                } else {
                    // Both sides under way, one fetching and one decoding.
                    for step in [
                        ReadStep::OpenOutgoing,
                        ReadStep::IndexOutgoing,
                        ReadStep::DecodeOutgoing,
                        ReadStep::OpenIncoming,
                        ReadStep::IndexIncoming,
                        ReadStep::DecodeIncoming,
                    ] {
                        request.progress.enter(step);
                    }
                    request.progress.segment(OUTGOING, Reading::Fetch);
                    request.progress.segment(INCOMING, Reading::Decode);
                    under_way = Some(tx);
                }
                request.reading = Some(rx);
            },
        );
        video.shaper.tick(&t);
    }
    assert_eq!(asked, 2, "reads");
    assert!(under_way.is_some(), "the second read was not held");
    let text = logs.text();
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("given up undecided"))
        .collect();
    assert_eq!(lines.len(), 1, "{text}");
    assert!(lines[0].contains(" WARN "), "not a warning: {}", lines[0]);
    for want in [
        "queued clip 1 (client_ref \"clip-b\") given up undecided",
        "from the ask to the end of each step so far: starting the thread ",
        " ms, decoding the incoming pictures ",
        "0 read decoder(s) open",
        "asked 2 time(s), first 2000 ms before the boundary",
        "1 read(s) answered without pictures",
        "a read was under way, decoding the outgoing pictures for ",
        " ms, decoding the incoming pictures for ",
        "; outgoing segments: fetching ",
        "; incoming segments: fetching 0 ms, decoding ",
    ] {
        assert!(lines[0].contains(want), "no `{want}`: {}", lines[0]);
    }
    assert_eq!(transitions_given_up(&group), 1);
}

/// A player that reads transitions' pictures from 8 s of recording at
/// [`BASE`], opened as for a source switch.
fn reader(root: &std::path::Path, block_id: &str) -> Arc<ReplayPlayer> {
    reader_opening(root, block_id, || {})
}

/// [`reader`], with `opening` run in each open of a side's source.
fn reader_opening(
    root: &std::path::Path,
    block_id: &str,
    opening: impl Fn() + Send + Sync + 'static,
) -> Arc<ReplayPlayer> {
    write_fast_source(root, 8);
    let index = source::open(
        &SourceSpec::Local(root.join("fast")),
        AuthMethod::None,
        root,
    )
    .unwrap();
    let appsrc = gst::ElementFactory::make("appsrc")
        .build()
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    let opened = Arc::clone(&index);
    let open: Arc<OpenSource> = Arc::new(move |uri: &str| -> Result<OpenedSource, String> {
        opening();
        Ok(OpenedSource {
            index: Arc::clone(&opened),
            uri: uri.to_string(),
            ident: Default::default(),
            media: Default::default(),
        })
    });
    ReplayPlayer::new(
        block_id,
        index,
        get_or_create(uuid::Uuid::new_v4(), "g"),
        &appsrc,
        2,
        4,
        Output {
            switching: Some(("cam".into(), open)),
            ..Default::default()
        },
        PipelineThreads::Outside,
    )
}

/// A cue and a queued clip with a 400 ms mix between them, the boundary at
/// tick 60, whose pictures `player` reads itself while its whole decoded
/// budget is held.
struct Waiting {
    group: Group,
    player: Arc<ReplayPlayer>,
    video: LiveVideo,
    /// Of the one read asked for: its thread holds it until it has answered.
    progress: Arc<ReadProgress>,
    room: Option<Counted>,
}

impl Waiting {
    /// Ask on tick 10 and return once the read waits for room.
    fn new(player: Arc<ReplayPlayer>) -> Self {
        let group = Group::new(25);
        group.cue(json!({}));
        group.cue_next(
            4 * S,
            2 * S,
            json!({"client_ref": "clip-b",
                "video_transition": {"type": "mix", "duration_ms": 400}}),
        );
        group.cmd(10, json!({"cmd": "play"}));
        let room = Counted::new(&player.transition_bytes, player.decoded_budget());
        let mut video = LiveVideo {
            block_id: player.block_id.clone(),
            ..Default::default()
        };
        video.read_ahead(&player, &group.video_tick(10), &output_caps());
        let request = video.request.as_ref().expect("nothing asked");
        assert!(request.reading.is_some(), "no read thread");
        let progress = Arc::clone(&request.progress);
        let waiting = Self {
            group,
            player,
            video,
            progress,
            room: Some(room),
        };
        waiting.until("the read to wait or end", || {
            !waiting.progress.waited.total().is_zero() || waiting.read_over()
        });
        assert!(
            !waiting.progress.waited.total().is_zero(),
            "the read did not wait for room"
        );
        assert_eq!(waiting.budget_waits(), 1);
        assert!(!waiting.read_over(), "the read ended with no room");
        waiting
    }

    fn budget_waits(&self) -> u64 {
        self.player.holding.budget_waits.load(Ordering::Relaxed)
    }

    /// The read's thread has ended: only the request and `self` hold its
    /// progress.
    fn read_over(&self) -> bool {
        Arc::strong_count(&self.progress) == 2
    }

    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn tick(&mut self, k: i64) {
        let t = self.group.video_tick(k);
        self.video.read_ahead(&self.player, &t, &output_caps());
        self.video.shaper.tick(&t);
    }
}

fn output_caps() -> gst::Caps {
    caps_of(gst_video::VideoFormat::Nv12, 320, 240)
}

/// The one warning in `logs`, which names the player and the clip and says
/// that the wait for room did `outcome` to the transition.
fn assert_waited_warning(logs: &str, block_id: &str, outcome: &str) {
    let warnings: Vec<&str> = logs.lines().filter(|l| l.contains(" WARN ")).collect();
    assert_eq!(warnings.len(), 1, "{logs}");
    let want = format!(
        "Replay {block_id}: the transition into queued clip 1 (client_ref \"clip-b\") \
         is {outcome}: its read waited "
    );
    assert!(warnings[0].contains(&want), "no `{want}`: {}", warnings[0]);
    assert!(
        warnings[0].contains("for room in the decoded budget"),
        "{}",
        warnings[0]
    );
    assert!(!warnings[0].contains("given up undecided"), "{logs}");
}

/// A transition whose read never gets room in the decoded budget is a cut
/// with a warning of its own, and giving it up ends the wait (#2096).
#[test]
fn a_transition_cut_by_the_wait_for_room_says_so() {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut waiting = Waiting::new(reader(root.path(), "waitcut"));
    let (logs, _guard) = crate::redact::test_logs::capture();
    for k in 11..=62 {
        waiting.tick(k);
    }
    assert!(waiting.video.shaper.joins.is_empty(), "not a cut");
    // With the room still held: the give-up alone ends the wait.
    waiting.until("the read given up to end", || waiting.read_over());
    assert!(waiting.room.is_some());
    assert_waited_warning(&logs.text(), "waitcut", "a cut");
    let given_up = &waiting.player.stats.transitions_given_up;
    assert_eq!(given_up.load(Ordering::Relaxed), 1);
    waiting.player.shutdown();
}

/// A transition whose read gets room only just before the boundary is
/// shortened, with a warning that names the clip (#2096).
#[test]
fn a_transition_shortened_by_the_wait_for_room_says_so() {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut waiting = Waiting::new(reader(root.path(), "waitshort"));
    let (logs, _guard) = crate::redact::test_logs::capture();
    for k in 11..=57 {
        waiting.tick(k);
    }
    assert!(
        waiting.video.shaper.joins.is_empty(),
        "planned with no room"
    );
    waiting.room = None;
    waiting.until("the read to end once there is room", || waiting.read_over());
    // Two frames before the boundary: of the mix's frames -5 to 5, -2 to 5.
    waiting.tick(58);
    let planned: Vec<i64> = waiting
        .video
        .shaper
        .joins
        .iter()
        .map(|j| j.window.end - j.window.start)
        .collect();
    assert_eq!(planned, [7], "{}", logs.text());
    assert_waited_warning(&logs.text(), "waitshort", "shortened to 7 of 10 frames");
    waiting.player.shutdown();
}

/// The two sides of a transition are read at the same time (#2107): each
/// side's open here waits for the other's, which sides read in turn never
/// give it.
#[test]
fn the_two_sides_of_a_transition_are_read_at_once() {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    let opens = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&opens);
    let player = reader_opening(root.path(), "atonce", move || {
        counted.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();
        while counted.load(Ordering::SeqCst) < 2 && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let group = Group::new(25);
    group.cue(json!({}));
    group.cue_next(
        4 * S,
        2 * S,
        json!({"video_transition": {"type": "mix", "duration_ms": 400}}),
    );
    group.cmd(10, json!({"cmd": "play"}));
    let mut video = LiveVideo {
        block_id: player.block_id.clone(),
        ..Default::default()
    };
    video.read_ahead(&player, &group.video_tick(10), &output_caps());
    let request = video.request.as_ref().expect("nothing asked");
    let progress = Arc::clone(&request.progress);
    let answer = request.reading.as_ref().expect("no read thread");
    let read = answer
        .recv_timeout(Duration::from_secs(30))
        .expect("no answer");
    assert!(read.is_some(), "the read failed");
    assert_eq!(opens.load(Ordering::SeqCst), 2, "opens");
    let incoming = progress.began(ReadStep::OpenIncoming).expect("no open");
    let outgoing = progress.ended(OUTGOING).expect("not ended");
    assert!(
        incoming < outgoing,
        "the incoming side began at {incoming:?}, after the outgoing ended at {outgoing:?}"
    );
    // Each side's fetches and decodes are timed apart.
    for side in [OUTGOING, INCOMING] {
        let (fetching, decoding) = progress.spent(side);
        assert!(!fetching.is_zero(), "side {side}: no fetch timed");
        assert!(!decoding.is_zero(), "side {side}: no decode timed");
    }
    player.shutdown();
}

/// A request dropped while its two sides open their sources fetches and
/// decodes none of their segments (#2107).
#[test]
fn a_read_of_a_dropped_request_fetches_no_segment() {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    let opens = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let (counted, gate) = (Arc::clone(&opens), Arc::clone(&dropped));
    let player = reader_opening(root.path(), "dropped", move || {
        counted.fetch_add(1, Ordering::SeqCst);
        let started = Instant::now();
        while !gate.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let group = Group::new(25);
    group.cue(json!({}));
    group.cue_next(
        4 * S,
        2 * S,
        json!({"video_transition": {"type": "mix", "duration_ms": 400}}),
    );
    group.cmd(10, json!({"cmd": "play"}));
    let mut video = LiveVideo {
        block_id: player.block_id.clone(),
        ..Default::default()
    };
    video.read_ahead(&player, &group.video_tick(10), &output_caps());
    let request = video.request.as_ref().expect("nothing asked");
    let progress = Arc::clone(&request.progress);
    let started = Instant::now();
    while opens.load(Ordering::SeqCst) < 2 {
        assert!(started.elapsed() < Duration::from_secs(10), "no two opens");
        std::thread::sleep(Duration::from_millis(1));
    }
    video.reset(&player);
    dropped.store(true, Ordering::SeqCst);
    while progress.ended(OUTGOING).is_none() || progress.ended(INCOMING).is_none() {
        assert!(started.elapsed() < Duration::from_secs(30), "not ended");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Both got past their index, to where the segments are read.
    for step in [ReadStep::DecodeOutgoing, ReadStep::DecodeIncoming] {
        assert!(progress.began(step).is_some(), "{step:?} not reached");
    }
    for side in [OUTGOING, INCOMING] {
        let (fetching, decoding) = progress.spent(side);
        assert!(fetching.is_zero(), "side {side}: fetched {fetching:?}");
        assert!(decoding.is_zero(), "side {side}: decoded {decoding:?}");
    }
    player.shutdown();
}

/// A request given up while its read is still pending changes nothing of the
/// picture: on every tick, before and after the give-up, the shaper asks for
/// the clip's own picture, in its own layout (#2107).
#[test]
fn a_request_given_up_with_its_read_pending_leaves_the_picture_alone() {
    let group = Group::new(25);
    group.cue(json!({}));
    group.cue_next(
        10 * S,
        2 * S,
        json!({"video_transition": {"type": "mix", "duration_ms": 400}}),
    );
    group.cmd(10, json!({"cmd": "play"}));
    let mut video = LiveVideo::default();
    // Held, so that the read never answers.
    let mut under_way = None;
    let mut flag = None;
    // The boundary is at tick 60.
    for k in 10..=70 {
        let t = group.video_tick(k);
        video.plan_ahead(
            &t,
            &group.camera,
            &AtomicUsize::new(0),
            || Some("cam".into()),
            |_, request| {
                let (tx, rx) = mpsc::sync_channel(1);
                under_way = Some(tx);
                flag = Some(Arc::clone(&request.given_up));
                request.reading = Some(rx);
            },
        );
        let shape = video.shaper.tick(&t);
        assert!(shape.op == Composite::default(), "tick {k}");
        assert!(shape.other.is_none(), "tick {k}");
        assert!(shape.held.is_none(), "tick {k}");
    }
    assert!(under_way.is_some(), "nothing asked");
    assert!(video.request.is_none(), "the request is still held");
    assert!(flag.expect("nothing asked").load(Ordering::Relaxed));
    assert_eq!(transitions_given_up(&group), 1);
}

/// The pictures of the next transition are asked for on the same tick as a
/// late one's boundary: the late one is still said and counted (#2107).
#[test]
fn a_late_transition_is_counted_when_the_next_one_is_already_due() {
    let group = Group::new(25);
    group.cue(json!({}));
    let mix = json!({"video_transition": {"type": "mix", "duration_ms": 400}});
    group.cue_next(10 * S, 2 * S, mix.clone());
    group.cue_next(20 * S, 2 * S, mix);
    group.cmd(10, json!({"cmd": "play"}));
    let mut video = LiveVideo::default();
    // Held, so that no read answers.
    let mut under_way = Vec::new();
    let (logs, _guard) = crate::redact::test_logs::capture();
    // The first boundary is at tick 60.
    for k in 10..=62 {
        let t = group.video_tick(k);
        video.plan_ahead(
            &t,
            &group.camera,
            &AtomicUsize::new(0),
            || Some("cam".into()),
            |_, request| {
                let (tx, rx) = mpsc::sync_channel(1);
                under_way.push(tx);
                request.reading = Some(rx);
            },
        );
        video.shaper.tick(&t);
    }
    assert_eq!(under_way.len(), 2, "reads");
    let text = logs.text();
    assert_eq!(text.matches("given up undecided").count(), 1, "{text}");
    assert!(text.contains("queued clip 1 given up undecided"), "{text}");
    assert_eq!(transitions_given_up(&group), 1);
}

/// A read that ends after its transition was given up says what each of its
/// steps took (#1936).
#[test]
fn a_late_read_says_when_each_step_ended() {
    let progress = ReadProgress::new();
    progress.enter(ReadStep::OpenOutgoing);
    progress.enter(ReadStep::IndexOutgoing);
    progress.enter(ReadStep::DecodeOutgoing);
    let (logs, _guard) = crate::redact::test_logs::capture();
    log_late_read("late_test", 1, &progress);
    let text = logs.text();
    assert_eq!(text.lines().count(), 1, "{text}");
    for want in [
        "Replay late_test: read for the transition into queued clip 1 ended after",
        "starting the thread ",
        "opening the outgoing source ",
        "reading the outgoing index ",
        "decoding the outgoing pictures ",
    ] {
        assert!(text.contains(want), "no `{want}`: {text}");
    }
    assert!(!text.contains("incoming"), "a step not reached: {text}");
    assert!(
        text.contains("; outgoing segments: fetching 0 ms, decoding 0 ms"),
        "{text}"
    );
}

/// With both sides under way, the late line has each side's steps and what
/// its segments took to fetch and to decode, apart (#2107).
#[test]
fn a_late_read_gives_both_sides_with_fetching_apart_from_decoding() {
    let progress = ReadProgress::new();
    let pause = || std::thread::sleep(Duration::from_millis(20));
    progress.enter(ReadStep::OpenOutgoing);
    progress.enter(ReadStep::OpenIncoming);
    progress.enter(ReadStep::DecodeOutgoing);
    progress.enter(ReadStep::DecodeIncoming);
    progress.segment(OUTGOING, Reading::Fetch);
    progress.segment(INCOMING, Reading::Decode);
    pause();
    progress.end_side(OUTGOING);
    progress.end_side(INCOMING);
    // A side that has ended takes no more time.
    pause();
    let (out, into) = (progress.spent(OUTGOING), progress.spent(INCOMING));
    assert!(out.0 >= Duration::from_millis(20), "{out:?}");
    assert!(out.1.is_zero(), "{out:?}");
    assert!(into.0.is_zero(), "{into:?}");
    assert!(into.1 >= Duration::from_millis(20), "{into:?}");
    let (logs, _guard) = crate::redact::test_logs::capture();
    log_late_read("sides_test", 1, &progress);
    let text = logs.text();
    for want in [
        "decoding the outgoing pictures ".to_string(),
        "decoding the incoming pictures ".to_string(),
        format!(
            "; outgoing segments: fetching {} ms, decoding 0 ms",
            out.0.as_millis()
        ),
        format!(
            "; incoming segments: fetching 0 ms, decoding {} ms",
            into.1.as_millis()
        ),
    ] {
        assert!(text.contains(&want), "no `{want}`: {text}");
    }
}

/// A [`Group`] with a cue of `secs` and a 1000 ms mix into a queued clip
/// "clip-b", playing from tick 10. At 25 fps and 2 s the boundary is at tick
/// 60 and the mix takes its frames -12 to 12.
fn mix_group(secs: i64) -> Group {
    let group = Group::new(25);
    group.cue(json!({"out": {"t": (BASE + secs * S).to_string()}}));
    group.cue_next(
        10 * S,
        2 * S,
        json!({"client_ref": "clip-b",
            "video_transition": {"type": "mix", "duration_ms": 1000}}),
    );
    group.cmd(10, json!({"cmd": "play"}));
    group
}

/// Tick `k` as the player takes it, changed by `change`, with the pictures
/// asked for already there.
fn take(video: &mut LiveVideo, group: &Group, k: i64, change: impl FnOnce(&mut VideoTick)) {
    let mut t = group.video_tick(k);
    change(&mut t);
    video.plan_ahead(
        &t,
        &group.camera,
        &AtomicUsize::new(0),
        || Some("cam".into()),
        |_, request| answer(request),
    );
    video.shaper_tick(&t, &group.camera);
}

/// The lines of `text` that have `what`.
fn lines_with<'a>(text: &'a str, what: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.contains(what)).collect()
}

/// Why a tick ends a mix, and the change to the tick that does it.
type Case = (&'static str, fn(&mut VideoTick));

/// A mix that has begun and ends because a source switch waits, or because
/// the incoming clip has no picture at the crossing, is a warning that names
/// the clip, and is counted (#2107).
#[test]
fn a_mix_cut_part_way_by_late_pictures_warns_and_is_counted() {
    let cases: [Case; 2] = [
        ("a source switch was waiting", |t| t.switching = true),
        ("the incoming clip had no picture", |t| {
            t.has_picture = false
        }),
    ];
    for (reason, change) in cases {
        let group = mix_group(2);
        let mut video = LiveVideo::default();
        let (logs, _guard) = crate::redact::test_logs::capture();
        for k in 10..60 {
            take(&mut video, &group, k, |_| {});
        }
        assert_eq!(transitions_given_up(&group), 0);
        for k in 60..=62 {
            take(&mut video, &group, k, change);
        }
        let text = logs.text();
        let lines = lines_with(&text, "ended early");
        assert_eq!(lines.len(), 1, "{text}");
        assert!(lines[0].contains(" WARN "), "not a warning: {}", lines[0]);
        let want = format!(
            "transition into queued clip 1 (client_ref \"clip-b\") ended early, {reason}: \
             drawn on 12 of 25 planned ticks, ended at frame -1"
        );
        assert!(lines[0].contains(&want), "no `{want}`: {}", lines[0]);
        assert_eq!(transitions_given_up(&group), 1);
    }
}

/// Change the clip queued, as tick `t` sees it.
fn change_next(t: &mut VideoTick, change: impl FnOnce(&mut QueueItem)) {
    let mut next = (**t.line.next.as_ref().expect("no clip queued")).clone();
    change(&mut next);
    t.line.next = Some(Arc::new(next));
}

/// A source other than the player's own, for a clip that names one.
fn other_source() -> OpenedSource {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    write_fast_source(root.path(), 1);
    let index = source::open(
        &SourceSpec::Local(root.path().join("fast")),
        AuthMethod::None,
        root.path(),
    )
    .unwrap();
    OpenedSource {
        index,
        uri: "other".into(),
        ident: Default::default(),
        media: Default::default(),
    }
}

/// A mix the operator ends is said at info level and not counted (#2107).
#[test]
fn a_mix_the_operator_ends_says_why_and_is_not_counted() {
    let cases: [Case; 8] = [
        ("a seek", |t| t.tai -= S),
        ("another clip or cue", |t| t.seq = 9),
        ("the speed changed", |t| t.speed = 0.5),
        (
            "the queued clip was removed or changed (no clip queued; playing seq 0)",
            |t| t.line.next = None,
        ),
        ("the out moved", |t| {
            t.line.region = Some(region(BASE + S / 2, None, None))
        }),
        (
            "the queued clip was removed or changed (another clip queued, seq 7; playing seq 0)",
            |t| {
                change_next(t, |n| {
                    n.seq = 7;
                    n.end += S;
                })
            },
        ),
        (
            "the queued clip was removed or changed (the same clip with a changed end; \
             playing seq 0)",
            |t| change_next(t, |n| n.end += S),
        ),
        (
            "the queued clip was removed or changed (the same clip with a changed source; \
             playing seq 0)",
            |t| change_next(t, |n| n.source = Some(("cam".into(), other_source()))),
        ),
    ];
    for (reason, change) in cases {
        let group = mix_group(2);
        let mut video = LiveVideo::default();
        let (logs, _guard) = crate::redact::test_logs::capture();
        for k in 10..59 {
            take(&mut video, &group, k, |_| {});
        }
        take(&mut video, &group, 59, change);
        let text = logs.text();
        let lines = lines_with(&text, "ended early");
        assert_eq!(lines.len(), 1, "{reason}: {text}");
        assert!(lines[0].contains(" INFO "), "not info: {}", lines[0]);
        let want = format!("(client_ref \"clip-b\") ended early, {reason}: drawn on ");
        assert!(lines[0].contains(&want), "no `{want}`: {}", lines[0]);
        assert_eq!(transitions_given_up(&group), 0, "{reason}");
    }
}

/// The line at the end of a transition says how many of its planned ticks
/// were drawn, and how many of those without the other picture (#2107).
#[test]
fn the_end_of_a_transition_says_its_planned_and_drawn_ticks() {
    // (The tick a switch waits from, whether the incoming pictures are lost,
    // what the line says.)
    for (cut_at, lost, want) in [
        (None, false, "25 of 25 planned ticks, 0 without"),
        (Some(60), false, "12 of 25 planned ticks, 0 without"),
        (None, true, "25 of 25 planned ticks, 12 without"),
    ] {
        let group = mix_group(2);
        let mut video = LiveVideo::default();
        let (logs, _guard) = crate::redact::test_logs::capture();
        for k in 10..80 {
            take(&mut video, &group, k, |t| {
                t.switching = cut_at.is_some_and(|c| k >= c);
            });
            // Planned before its first frame: take the incoming pictures
            // away, and keep their layout.
            if lost && k == 20 {
                assert_eq!(video.shaper.joins.len(), 1, "not planned");
                video.shaper.joins[0].incoming.pictures.frames.clear();
            }
        }
        video.cost.report("counted");
        let text = logs.text();
        let lines = lines_with(&text, "transitions drawn on");
        assert_eq!(lines.len(), 1, "{text}");
        assert!(lines[0].contains(want), "no `{want}`: {}", lines[0]);
    }
}

/// A request replaced part way through its lead says why, once; one made in
/// time says nothing (#2107).
#[test]
fn a_replaced_ask_says_why() {
    // The boundary is at tick 160, and the full lead 100 ticks before it.
    let group = mix_group(6);
    let mut video = LiveVideo::default();
    let (logs, _guard) = crate::redact::test_logs::capture();
    for k in 10..110 {
        let mut t = group.video_tick(k);
        // The end moves a second earlier, mid-lead.
        if k >= 100 {
            t.line.out = t.line.out.map(|o| o - S);
        }
        video.plan_ahead(
            &t,
            &group.camera,
            &AtomicUsize::new(0),
            || Some("cam".into()),
            // Never answered, so that the request stays undecided.
            |_, _| {},
        );
        if k == 99 {
            let text = logs.text();
            assert!(video.request.is_some(), "nothing asked");
            assert!(lines_with(&text, " asked ").is_empty(), "{text}");
        }
    }
    let text = logs.text();
    let lines = lines_with(&text, " asked again");
    assert_eq!(lines.len(), 1, "{text}");
    assert!(lines[0].contains(" INFO "), "{}", lines[0]);
    assert!(
        lines[0].contains("queued clip 1 (client_ref \"clip-b\") asked again")
            && lines[0].ends_with(": the end time changed"),
        "{}",
        lines[0]
    );
}

/// A first ask made with less than the full lead says why, once (#2107).
#[test]
fn a_late_ask_says_why() {
    // A clip queued 2 s before the boundary at tick 160.
    let queued_late = |switch_until: i64| {
        let group = Group::new(25);
        group.cue(json!({"out": {"t": (BASE + 6 * S).to_string()}}));
        group.cmd(10, json!({"cmd": "play"}));
        let mut video = LiveVideo::default();
        let (logs, _guard) = crate::redact::test_logs::capture();
        for k in 10..130 {
            if k == 110 {
                group.cmd(
                    k,
                    json!({"cmd": "cue_next", "in": {"t": (BASE + 10 * S).to_string()},
                        "out": {"t": (BASE + 12 * S).to_string()},
                        "video_transition": {"type": "mix", "duration_ms": 1000}}),
                );
            }
            take(&mut video, &group, k, |t| {
                t.switching = (110..switch_until).contains(&k)
            });
        }
        logs.text()
    };
    for (switch_until, reason) in [
        (110, "the next clip was queued late"),
        (115, "a source switch was under way"),
    ] {
        let text = queued_late(switch_until);
        let lines = lines_with(&text, " asked late");
        assert_eq!(lines.len(), 1, "{text}");
        assert!(lines[0].contains(" INFO "), "{}", lines[0]);
        assert!(lines[0].ends_with(reason), "no `{reason}`: {}", lines[0]);
    }
}
