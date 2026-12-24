//! Playback's transitions on synthetic signals: the group's real timeline and
//! commands, the shaper, and the tick thread's audio outputs. The two clips
//! are two sources: each has its own store, and the output reads only the
//! store of the clip playing.

use super::*;
use crate::blocks::builtin::mediaplayer::replay::audio::{AudioClip, AudioOut, Want, RATE};
use crate::blocks::builtin::mediaplayer::replay::audio_tracks::TrackRouter;
use crate::blocks::builtin::mediaplayer::replay::timeline::{
    parse_command, PlayerConfig, PlayerStats, ReplayTimeline,
};
use std::sync::atomic::Ordering;

const BASE: i64 = 1_800_000_000_000_000_000;
const S: i64 = 1_000_000_000;
const PERIOD_NS: i64 = 20_000_000;
/// Samples per tick.
const N: usize = 960;

/// Both sources: 60 s of constant tracks, track `k` at `values[k]`.
fn source(values: &[f32]) -> EdgeAudio {
    let mut store = AudioStore::default();
    for (track, v) in values.iter().enumerate() {
        store.insert(AudioClip {
            track,
            seg: 1,
            start: audio::sample_of(BASE),
            data: Arc::new(vec![*v; 30 * RATE as usize * CHANNELS]),
        });
    }
    EdgeAudio {
        store: Arc::new(store),
        recorded: vec![(audio::sample_of(BASE), audio::sample_of(BASE + 30 * S))],
        offset_ns: 0,
    }
}

struct Rig {
    tl: Arc<ReplayTimeline>,
    _player: Arc<PlayerStats>,
    shaper: LiveShaper,
    sum: AudioOut,
    pads: TrackRouter,
    /// The first clip's source (in 2 s), and the second's (in 20 s).
    a: EdgeAudio,
    b: EdgeAudio,
    k: i64,
}

impl Rig {
    fn new(a: &[f32], b: &[f32]) -> Self {
        let tl = crate::blocks::builtin::mediaplayer::replay::timeline::get_or_create(
            uuid::Uuid::new_v4(),
            "live-transitions",
        );
        let player = Arc::new(PlayerStats::with_config("cam", PlayerConfig::default()));
        player.start_tai.store(BASE, Ordering::Relaxed);
        player.end_tai.store(BASE + 30 * S, Ordering::Relaxed);
        player.init_grid(50, 1, BASE);
        tl.register_player(&player);
        Self {
            tl,
            _player: player,
            shaper: LiveShaper::default(),
            sum: AudioOut::new(),
            pads: TrackRouter::new(2),
            a: source(a),
            b: source(b),
            k: 0,
        }
    }

    fn command(&self, json: serde_json::Value) {
        let req = parse_command(json).expect("parses");
        self.tl
            .apply_req_at(req, self.k * PERIOD_NS)
            .expect("applies");
    }

    /// Cue one second of the first clip and play it; `extra` goes in the cue.
    fn cue_and_play(&self, extra: serde_json::Value) {
        let mut cue = serde_json::json!({"cmd": "cue",
            "in": {"t": (BASE + 2 * S).to_string()}, "out": {"t": (BASE + 3 * S).to_string()}});
        for (k, v) in extra.as_object().expect("an object") {
            cue[k] = v.clone();
        }
        self.command(cue);
        self.command(serde_json::json!({"cmd": "play"}));
    }

    /// Queue one second of the second clip; `extra` goes in the command.
    fn queue(&self, extra: serde_json::Value) {
        let mut next = serde_json::json!({"cmd": "cue_next",
            "in": {"t": (BASE + 20 * S).to_string()}, "out": {"t": (BASE + 21 * S).to_string()}});
        for (k, v) in extra.as_object().expect("an object") {
            next[k] = v.clone();
        }
        self.command(next);
    }

    /// One tick as the player's loop runs it: `audio_out`, then the pads.
    fn tick(&mut self) -> Vec<Vec<f32>> {
        let rt = self.k * PERIOD_NS;
        self.k += 1;
        let (tai, seq, speed, tracks) = self.tl.cursor_tick(rt).expect("a cursor");
        let line = self.tl.audio_line(rt).expect("a line");
        let t = Tick {
            rt,
            rate: (50, 1),
            tai,
            speed,
            seq,
            tracks,
            group_tracks: self.tl.audio_track_mask(),
            on: self.tl.audio_on(),
            line,
        };
        self.shaper.tick(&t);
        if self.shaper.need(&t).is_some() {
            self.shaper.plan(&t, Some(&self.a), Some(&self.b));
        }
        let shown = if seq == 0 { &self.a } else { &self.b };
        let want = Want {
            source_ns: Some(tai),
            active: heard(speed),
            tracks,
        };
        let shaper = &mut self.shaper;
        let pads = self.pads.chunks_shaped(
            &shown.store,
            rt,
            PERIOD_NS,
            want,
            |k, first, samples| shaper.apply_track(k, first, samples),
        );
        let sum = self
            .sum
            .chunk_shaped(&shown.store, rt, PERIOD_NS, want, |first, samples| {
                shaper.apply(first, samples)
            });
        std::iter::once(sum)
            .chain(pads)
            .map(|c| c.expect("a chunk per tick").samples)
            .collect()
    }

    /// The left channel of every output from tick 0 up to tick `until`,
    /// appended to `out`.
    fn run(&mut self, until: i64, out: &mut [Vec<f32>; 3]) {
        while self.k < until {
            for (o, c) in out.iter_mut().zip(self.tick()) {
                o.extend(c.iter().step_by(CHANNELS));
            }
        }
    }
}

/// The sample `ms` after the start of the run; the boundary is at 1000.
fn at(ms: i64) -> usize {
    samples_of_ms(ms) as usize
}

/// The largest step between two samples after the first fade-in: a click.
fn step(v: &[f32]) -> f32 {
    v[N..]
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max)
}

/// No step larger than the player's 5 ms fade of a full-scale signal makes.
const NO_CLICK: f32 = 0.02;

fn mix(ms: i64) -> serde_json::Value {
    serde_json::json!({"transition": {"type": "mix", "duration_ms": ms, "curve": "linear"}})
}

#[test]
fn without_a_transition_the_samples_are_the_players_own() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.cue_and_play(serde_json::json!({}));
    rig.queue(serde_json::json!({}));
    let mut plain = AudioOut::new();
    while rig.k < 70 {
        let rt = rig.k * PERIOD_NS;
        let shaped = rig.tick();
        let (tai, seq, speed, tracks) = rig.tl.cursor_tick(rt).unwrap();
        let store = if seq == 0 { &rig.a.store } else { &rig.b.store };
        let want = Want {
            source_ns: Some(tai),
            active: heard(speed),
            tracks,
        };
        let own = plain.chunk(store, rt, PERIOD_NS, want).unwrap();
        assert_eq!(shaped[0], own.samples, "tick at {}", rt);
    }
}

#[test]
fn a_mix_has_both_sources_and_each_pad_its_own_track() {
    let mut rig = Rig::new(&[0.5, 0.0], &[0.0, 0.25]);
    rig.cue_and_play(serde_json::json!({}));
    rig.queue(mix(200));
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(70, &mut out);
    let [sum, first, second] = out;
    let near = |v: f32, want: f32| (v - want).abs() < 0.01;
    for (ms, old, new) in [
        (850, 0.5, 0.0),
        (950, 0.375, 0.0625),
        (1000, 0.25, 0.125),
        (1050, 0.125, 0.1875),
        (1150, 0.0, 0.25),
    ] {
        assert!(near(sum[at(ms)], old + new), "{} ms: {}", ms, sum[at(ms)]);
        assert!(near(first[at(ms)], old), "{} ms: {}", ms, first[at(ms)]);
        assert!(near(second[at(ms)], new), "{} ms: {}", ms, second[at(ms)]);
    }
    assert!(step(&sum) < NO_CLICK, "{}", step(&sum));
}

#[test]
fn a_mix_of_full_scale_clips_stays_within_full_scale() {
    let mut rig = Rig::new(&[1.0], &[1.0]);
    rig.cue_and_play(serde_json::json!({}));
    rig.queue(serde_json::json!({"transition": {"type": "mix", "duration_ms": 200}}));
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(70, &mut out);
    for (i, o) in out.iter().enumerate() {
        assert!(o.iter().all(|v| v.abs() <= 1.0), "output {}", i);
    }
}

#[test]
fn a_clip_queued_late_gets_a_shortened_transition() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.cue_and_play(serde_json::json!({}));
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(48, &mut out);
    rig.queue(mix(400));
    rig.run(70, &mut out);
    let sum = &out[0];
    assert!((sum[at(950)] - 0.5).abs() < 0.02, "not before it is queued");
    assert!(sum[at(1100)] < 0.45 && sum[at(1100)] > 0.25, "still mixing");
    assert!((sum[at(1220)] - 0.25).abs() < 0.01);
    assert!(step(sum) < NO_CLICK, "{}", step(sum));
}

#[test]
fn a_pause_during_a_transition_ends_it_without_a_click() {
    for pause_at in [47, 52] {
        let mut rig = Rig::new(&[0.5], &[0.25]);
        rig.cue_and_play(serde_json::json!({}));
        rig.queue(mix(200));
        let mut out: [Vec<f32>; 3] = Default::default();
        rig.run(pause_at, &mut out);
        rig.command(serde_json::json!({"cmd": "pause"}));
        rig.run(70, &mut out);
        for o in &out[..2] {
            assert!(step(o) < NO_CLICK, "pause at {}: {}", pause_at, step(o));
            let after = (pause_at as usize) * N + FADE;
            assert!(o[after..].iter().all(|v| *v == 0.0), "silent once paused");
        }
    }
}

#[test]
fn removing_the_queued_clip_during_a_transition_gives_no_click() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.cue_and_play(serde_json::json!({}));
    rig.queue(mix(200));
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(47, &mut out);
    rig.command(serde_json::json!({"cmd": "clear_queue"}));
    rig.run(49, &mut out);
    let sum = &out[0];
    assert!((sum[at(970)] - 0.5).abs() < 0.01, "the clip goes on alone");
    assert!(step(sum) < NO_CLICK, "{}", step(sum));
}

#[test]
fn replacing_the_queued_clip_with_the_same_does_not_interrupt() {
    let run = |replace: bool| {
        let mut rig = Rig::new(&[0.5], &[0.25]);
        rig.cue_and_play(serde_json::json!({}));
        rig.queue(mix(200));
        let mut out: [Vec<f32>; 3] = Default::default();
        rig.run(47, &mut out);
        if replace {
            let mut same = mix(200);
            same["replace"] = serde_json::json!(true);
            rig.queue(same);
        }
        rig.run(70, &mut out);
        out
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn a_fade_in_and_a_fade_out_reach_silence_at_in_and_out() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.cue_and_play(serde_json::json!({"fade_in_ms": 500, "fade_out_ms": 500}));
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(60, &mut out);
    for o in &out[..2] {
        assert!(o[0].abs() < 0.001);
        assert!((o[at(250)] - 0.25).abs() < 0.01, "{}", o[at(250)]);
        assert!((o[at(750)] - 0.25).abs() < 0.01, "{}", o[at(750)]);
        assert!(o[at(1000) - 1].abs() < 0.001);
        assert!(o[at(1000)..].iter().all(|v| *v == 0.0), "nothing after out");
    }
}

#[test]
fn a_fade_out_with_a_clip_queued_behind_is_not_heard() {
    let mut rig = Rig::new(&[0.5], &[0.5]);
    rig.cue_and_play(serde_json::json!({"fade_out_ms": 500}));
    rig.queue(serde_json::json!({}));
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(70, &mut out);
    assert!((out[0][at(900)] - 0.5).abs() < 0.01, "{}", out[0][at(900)]);
}

#[test]
fn values_outside_the_limits_are_refused() {
    let rig = Rig::new(&[0.5], &[0.5]);
    rig.cue_and_play(serde_json::json!({}));
    for bad in [
        serde_json::json!({"fade_out_ms": 2001}),
        serde_json::json!({"transition": {"type": "mix", "duration_ms": 2001}}),
        serde_json::json!({"transition": {"type": "cut", "offset_ms": -2001}}),
    ] {
        let mut next = serde_json::json!({"cmd": "cue_next",
            "in": {"t": (BASE + 20 * S).to_string()}, "out": {"t": (BASE + 21 * S).to_string()}});
        for (k, v) in bad.as_object().unwrap() {
            next[k] = v.clone();
        }
        let e = rig
            .tl
            .apply_req_at(parse_command(next).unwrap(), 0)
            .expect_err("refused");
        assert!(e.message().contains("cue_next"), "{}", e);
    }
}
