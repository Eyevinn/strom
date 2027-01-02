//! Playback's transitions on synthetic signals: the group's real timeline and
//! commands, the shaper, and the tick thread's audio outputs. The two clips
//! are two sources: each has its own store, and the output reads only the
//! store of the clip playing.

use super::*;
use crate::blocks::builtin::mediaplayer::replay::audio::{AudioClip, AudioOut, Want};
use crate::blocks::builtin::mediaplayer::replay::audio_tracks::tests::{
    drain, write_source, Heard, BASE as SOURCE_BASE,
};
use crate::blocks::builtin::mediaplayer::replay::audio_tracks::TrackRouter;
use crate::blocks::builtin::mediaplayer::replay::decode::audio_available;
use crate::blocks::builtin::mediaplayer::replay::tests::transitions::{
    run as export, sources, Export, HZ_A, HZ_B,
};
use crate::blocks::builtin::mediaplayer::replay::timeline::{
    parse_command, tick_rt, PlayerConfig, PlayerStats, ReplayTimeline,
};
use crate::blocks::builtin::mediaplayer::replay::{build, skip_for_missing_elements};
use crate::gst::SessionThreadConfig;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use strom_types::mediaplayer::{
    AUDIO_OUT_TRACKS_PROPERTY, AUDIO_PROPERTY, GROUP_PROPERTY, SOURCE_PROPERTY,
};
use strom_types::replay::{ReplayEventKind, ReplayInstant};
use strom_types::PropertyValue;

const BASE: i64 = 1_800_000_000_000_000_000;
const S: i64 = 1_000_000_000;
const PERIOD_NS: i64 = 20_000_000;
/// Samples per tick.
const N: usize = 960;

/// Both sources: 60 s of constant tracks, track `k` at `values[k]`.
fn source(values: &[f32]) -> EdgeAudio {
    source_until(values, 30_000)
}

/// [`source`] recorded up to `ms` after [`BASE`] only.
fn source_until(values: &[f32], ms: i64) -> EdgeAudio {
    let end = audio::sample_of(BASE + ms * 1_000_000);
    let frames = (end - audio::sample_of(BASE)) as usize;
    let mut store = AudioStore::default();
    for (track, v) in values.iter().enumerate() {
        store.insert(AudioClip {
            track,
            seg: 1,
            start: audio::sample_of(BASE),
            data: Arc::new(vec![*v; frames * CHANNELS]),
        });
    }
    EdgeAudio {
        store: Arc::new(store),
        recorded: vec![(audio::sample_of(BASE), end)],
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
    /// The third clip's source, where it is not the second's.
    c: Option<EdgeAudio>,
    /// What the reads for a transition get, where it is not what plays.
    read: Option<(EdgeAudio, EdgeAudio)>,
    /// No audio is read once the second clip plays.
    no_later_reads: bool,
    /// The tick the read for a transition is held from, handed over as
    /// [`LiveTransitions::tick`] does. `None`: planned on the first tick that
    /// needs it.
    read_at: Option<i64>,
    /// The first tick a transition was planned on.
    planned_at: Option<i64>,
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
            c: None,
            read: None,
            no_later_reads: false,
            read_at: None,
            planned_at: None,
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
        self.tick_chunks().into_iter().map(|c| c.samples).collect()
    }

    /// [`Self::tick`], with where each output's audio goes.
    fn tick_chunks(&mut self) -> Vec<audio::Chunk> {
        let k = self.k;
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
        let need = self
            .shaper
            .need(&t)
            .filter(|_| !(self.no_later_reads && seq > 0));
        if let Some(need) = need {
            let (a, b) = self
                .read
                .as_ref()
                .map_or((&self.a, &self.b), |(a, b)| (a, b));
            let planned = self.read_at.is_none_or(|from| {
                k >= from && (LiveShaper::complete(&t, &need, a, b) || LiveShaper::due(&t, &need))
            });
            if planned {
                self.shaper.plan(&t, Some(a), Some(b));
                if self.shaper.planned(need.next.seq) {
                    self.planned_at.get_or_insert(k);
                }
            }
        }
        let shown = match (seq, &self.c) {
            (0, _) => &self.a,
            (2, Some(c)) => c,
            _ => &self.b,
        };
        let want = Want {
            source_ns: Some(tai),
            active: heard(speed),
            tracks,
        };
        let shaper = &mut self.shaper;
        let pads =
            self.pads
                .chunks_shaped(&shown.store, rt, PERIOD_NS, want, |k, first, samples| {
                    shaper.apply_track(k, first, samples)
                });
        let sum = self
            .sum
            .chunk_shaped(&shown.store, rt, PERIOD_NS, want, |first, samples| {
                shaper.apply(first, samples)
            });
        std::iter::once(sum)
            .chain(pads)
            .map(|c| c.expect("a chunk per tick"))
            .collect()
    }

    /// The player's loop waking at running time `woke` for the next tick:
    /// more than two periods late, it goes on from the current tick and
    /// makes nothing for the ones between. A copy of that rule in
    /// `ReplayPlayer::tick_loop`, which the rig does not run.
    fn wake(&mut self, woke: i64) {
        if woke > self.k * PERIOD_NS + 2 * PERIOD_NS {
            self.k = (woke + PERIOD_NS - 1) / PERIOD_NS;
        }
    }

    /// [`Self::run`], with each chunk at its PTS: what no chunk brought stays
    /// as `out` had it.
    fn run_placed(&mut self, until: i64, out: &mut [Vec<f32>; 3]) {
        while self.k < until {
            for (o, c) in out.iter_mut().zip(self.tick_chunks()) {
                let from = audio::sample_of(c.pts_ns) as usize;
                for (i, v) in c.samples.iter().step_by(CHANNELS).enumerate() {
                    o[from + i] = *v;
                }
            }
        }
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

/// The fade-out of a queued clip, `end` ms after the start of the run: full
/// level before it, half in its middle, silent at the out and after it.
fn assert_fades_out_to(out: &[Vec<f32>; 3], end: i64) {
    for o in &out[..2] {
        for (ms, want) in [(end - 750, 0.25), (end - 250, 0.125)] {
            assert!((o[at(ms)] - want).abs() < 0.005, "{} ms: {}", ms, o[at(ms)]);
        }
        assert!(o[at(end) - 1].abs() < 0.001, "{}", o[at(end) - 1]);
        assert!(o[at(end)..].iter().all(|v| *v == 0.0), "nothing after out");
    }
}

#[test]
fn a_queued_clips_fade_out_reaches_silence_at_its_out() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.cue_and_play(serde_json::json!({}));
    rig.queue(serde_json::json!({"fade_out_ms": 500}));
    let mut out: [Vec<f32>; 3] = Default::default();
    // The queued clip is [1000, 2000) ms.
    rig.run(110, &mut out);
    assert_fades_out_to(&out, 2000);
}

/// The clip queued after the cue froze at its out: `play` starts it.
#[test]
fn a_queued_clip_started_by_play_fades_out_too() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.cue_and_play(serde_json::json!({}));
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(60, &mut out);
    rig.queue(serde_json::json!({"fade_out_ms": 500}));
    rig.command(serde_json::json!({"cmd": "play"}));
    // The queued clip is [1200, 2200) ms.
    rig.run(120, &mut out);
    assert_fades_out_to(&out, 2200);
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

/// A source whose level moves with the sample, from `level` up to half as much
/// again, so that audio read from the wrong place differs.
fn varying(level: f32) -> EdgeAudio {
    let start = audio::sample_of(BASE);
    let frames = (audio::sample_of(BASE + 30 * S) - start) as usize;
    let data = (0..frames)
        .flat_map(|i| [level * (1.0 + (i % 4801) as f32 / 9602.0); CHANNELS])
        .collect();
    let mut store = AudioStore::default();
    store.insert(AudioClip {
        track: 0,
        seg: 1,
        start,
        data: Arc::new(data),
    });
    EdgeAudio {
        store: Arc::new(store),
        ..source(&[])
    }
}

/// The stretches of `0..len` for which `is` holds.
fn stretches(len: usize, is: impl Fn(usize) -> bool) -> Vec<Range<usize>> {
    let mut found: Vec<Range<usize>> = Vec::new();
    for i in (0..len).filter(|i| is(*i)) {
        match found.last_mut() {
            Some(r) if r.end == i => r.end += 1,
            _ => found.push(i..i + 1),
        }
    }
    found
}

fn in_ms(stretches: &[Range<usize>]) -> String {
    let ms: Vec<String> = stretches
        .iter()
        .map(|r| format!("{:.2}..{:.2}", r.start as f64 / 48.0, r.end as f64 / 48.0))
        .collect();
    format!("[{}]", ms.join(", "))
}

/// A 200 ms mix around 1000 ms with ticks skipped, against the same run with
/// none skipped, over 3 s.
///
/// A skip of up to 200 ms leaves no gap: the next tick's audio starts where
/// the last one ended (`MAX_CATCH_UP` in `audio`). A longer one leaves a gap
/// of exactly the skipped ticks (#1751).
///
/// Audio made up that way is not always the audio of a run on time, which
/// this asserts as it is today. The shaper looks at the late tick's own time,
/// not at where its audio starts: a mix that is over by then is not applied
/// to the made-up samples, and before the mix starts they come from the
/// source shown now, the next clip's.
#[test]
fn only_skipped_ticks_leave_a_gap_and_audio_made_up_late_can_lose_a_mix() {
    let (a, b) = (varying(0.5), varying(0.25));
    let run = |skip: Option<(i64, i64)>| {
        let mut rig = Rig::new(&[0.5], &[0.25]);
        rig.a = a.clone();
        rig.b = b.clone();
        rig.cue_and_play(serde_json::json!({}));
        let mut next = mix(200);
        next["out"] = serde_json::json!({"t": (BASE + 22 * S).to_string()});
        rig.queue(next);
        let mut out: [Vec<f32>; 3] = std::array::from_fn(|_| vec![f32::NAN; at(3000)]);
        if let Some((first_skipped, resumed)) = skip {
            rig.run_placed(first_skipped, &mut out);
            rig.wake(resumed * PERIOD_NS);
            assert_eq!(rig.k, resumed, "the ticks skipped");
        }
        rig.run_placed(150, &mut out);
        out
    };
    let on_time = run(None);
    assert!(on_time.iter().flatten().all(|v| v.is_finite()));

    // The first tick skipped, the tick that runs next, the gap it leaves, and
    // where the audio may differ from the run on time.
    type Skip = (
        &'static str,
        i64,
        i64,
        Option<Range<usize>>,
        Option<Range<usize>>,
    );
    #[rustfmt::skip]
    let cases: [Skip; 5] = [
        ("60 ms in the mix",            46, 49, None, None),
        ("200 ms over the mix's start", 44, 54, None, Some(at(880)..at(900))),
        ("200 ms to the mix's end",     45, 55, None, Some(at(900)..at(1100))),
        ("300 ms from the mix on",      47, 62, Some(at(940)..at(1240)),
                                                Some(at(1240)..at(1240) + FADE)),
        ("220 ms into the mix",         42, 53, Some(at(840)..at(1060)), None),
    ];
    let mut outputs = Vec::new();
    for (name, first_skipped, resumed, gap, may_differ) in cases {
        let late = run(Some((first_skipped, resumed)));
        let gap: Vec<Range<usize>> = gap.into_iter().collect();
        for (n, (late, on_time)) in late.iter().zip(&on_time).enumerate() {
            let gaps = stretches(late.len(), |i| !late[i].is_finite());
            let differs = stretches(late.len(), |i| late[i].is_finite() && late[i] != on_time[i]);
            // Not `eprintln!`: libtest would keep it from a passing test's log.
            writeln!(
                std::io::stderr(),
                "late ticks, {name}, output {n}: gaps in ms {}, differs in ms {}",
                in_ms(&gaps),
                in_ms(&differs)
            )
            .unwrap();
            assert_eq!(gaps, gap, "{name}, output {n}");
            let inside = |r: &Range<usize>| {
                may_differ
                    .as_ref()
                    .is_some_and(|m| m.start <= r.start && r.end <= m.end)
            };
            assert!(
                differs.iter().all(inside),
                "{name}, output {n}: differs in ms {}",
                in_ms(&differs)
            );
        }
        outputs.push(late);
    }

    // Before the mix, every made-up sample is the next clip's.
    let early = &outputs[1][0];
    assert!(early[at(880)..at(900)].iter().all(|v| *v < 0.376));
    assert!(on_time[0][at(880)..at(900)].iter().all(|v| *v >= 0.5));
    // The whole mix is lost: the next clip alone from where it should start.
    let lost = &outputs[2][0];
    assert!(lost[at(900)..at(1100)].iter().all(|v| *v < 0.376));
    assert!(on_time[0][at(950)] - lost[at(950)] > 0.05);
}

/// The mean level of `pad` within 10 ms of `ms`, as a gain of `level`.
fn gain_at(pad: &[f32], level: f32, ms: i64) -> f32 {
    let around = &pad[at(ms - 10)..at(ms + 10)];
    around.iter().sum::<f32>() / around.len() as f32 / level
}

/// The read of a 200 ms equal-power mix handed over on different ticks. The
/// boundary is tick 50 (1000 ms), the plan is due from tick 35 and the mix at
/// offset 0 starts on tick 45. A read held after that gives a shorter mix,
/// and one held at the boundary or later a cut (#1751).
#[test]
fn a_late_read_gives_a_shorter_mix_or_a_cut() {
    // The (outgoing, incoming) gains at each point.
    type Gains = [(f32, f32); 3];
    const FULL: Gains = [(0.988, 0.156), (0.707, 0.707), (0.156, 0.988)];
    // Handed over 20, 60 and 80 ms after the mix should have started.
    const LATE_20: Gains = [(1.0, 0.022), (0.766, 0.643), (0.174, 0.985)];
    const LATE_60: Gains = [(1.0, 0.0), (0.901, 0.434), (0.223, 0.975)];
    const LATE_80: Gains = [(1.0, 0.0), (0.966, 0.259), (0.259, 0.966)];
    const CUT: Gains = [(1.0, 0.0), (0.5, 0.5), (0.0, 1.0)];
    const CUT_OFFSET_150: Gains = [(0.0, 1.0), (0.0, 1.0), (0.0, 1.0)];
    // A recording 150 ms past the out when read: short of the 200 ms a mix
    // could use, so the plan waits until it is due.
    let short = || (source_until(&[0.5, 0.0], 3_150), source(&[0.0, 0.25]));
    // The offset, the tick the read is held from, whether it is short, the
    // tick the transition is planned on, and the gains.
    #[rustfmt::skip]
    let cases: [(i64, i64, bool, Option<i64>, Gains); 12] = [
        (0,   10, false, Some(10), FULL),
        (0,   10, true,  Some(35), FULL),
        (0,   35, false, Some(35), FULL),
        (0,   45, false, Some(45), FULL),
        (0,   46, false, Some(46), LATE_20),
        (0,   48, false, Some(48), LATE_60),
        (0,   49, false, Some(49), LATE_80),
        (0,   50, false, None,     CUT),
        (0,   55, false, None,     CUT),
        (150, 45, false, Some(45), FULL),
        (150, 49, false, Some(49), FULL),
        (150, 50, false, None,     CUT_OFFSET_150),
    ];
    for (offset_ms, read_at, is_short, planned_at, gains) in cases {
        let mut rig = Rig::new(&[0.5, 0.0], &[0.0, 0.25]);
        rig.read_at = Some(read_at);
        rig.read = is_short.then(short);
        rig.cue_and_play(serde_json::json!({}));
        rig.queue(
            serde_json::json!({"transition": {"type": "mix", "duration_ms": 200,
            "offset_ms": offset_ms, "curve": "equal_power"}}),
        );
        let mut out: [Vec<f32>; 3] = Default::default();
        rig.run(80, &mut out);
        let [_, outgoing, incoming] = out;
        let middle = 1000 + offset_ms;
        let points = [
            (500, (1.0, 0.0)),
            (middle - 80, gains[0]),
            (middle, gains[1]),
            (middle + 80, gains[2]),
            (1500, (0.0, 1.0)),
        ];
        let played: Vec<(i64, f32, f32)> = points
            .iter()
            .map(|(ms, _)| {
                let old = gain_at(&outgoing, 0.5, *ms);
                let new = gain_at(&incoming, 0.25, *ms);
                (*ms, old, new)
            })
            .collect();
        let what = format!(
            "offset {offset_ms} ms, read held from tick {read_at} (short: {is_short}), \
             planned on tick {:?}",
            rig.planned_at
        );
        // Not `eprintln!`: libtest would keep it from a passing test's log.
        writeln!(
            std::io::stderr(),
            "late read, {what}: (ms, outgoing, incoming) {played:.3?}"
        )
        .unwrap();
        assert_eq!(rig.planned_at, planned_at, "{what}");
        for ((ms, (old, new)), (_, got_old, got_new)) in points.iter().zip(&played) {
            assert!(
                (got_old - old).abs() <= 0.08 && (got_new - new).abs() <= 0.08,
                "{what}: at {ms} ms ({got_old:.3}, {got_new:.3}), not ({old}, {new})"
            );
        }
    }
}

/// Play the two clips with a 200 ms mix, the reads getting `read`.
fn run_with_read(read: Option<(EdgeAudio, EdgeAudio)>, queued: serde_json::Value) -> [Vec<f32>; 3] {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.read = read;
    rig.cue_and_play(serde_json::json!({}));
    rig.queue(queued);
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(70, &mut out);
    out
}

#[test]
fn a_read_that_ends_before_the_out_replaces_nothing() {
    // The recording had reached 100 ms short of the out when it was read.
    let stale = (source_until(&[0.5], 2_900), source(&[0.25]));
    let plain = run_with_read(None, serde_json::json!({}));
    assert_eq!(run_with_read(Some(stale), mix(200)), plain);
}

#[test]
fn a_read_that_ends_just_after_the_in_replaces_nothing() {
    // 50 ms after the in: the mix would go on for 100 ms.
    let stale = (source(&[0.5]), source_until(&[0.25], 20_050));
    let plain = run_with_read(None, serde_json::json!({}));
    assert_eq!(run_with_read(Some(stale), mix(200)), plain);
}

#[test]
fn a_mix_with_50_ms_of_media_after_the_out_is_shortened() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.a = source_until(&[0.5], 3_050);
    rig.cue_and_play(serde_json::json!({}));
    rig.queue(mix(200));
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(70, &mut out);
    let sum = &out[0];
    for (ms, want) in [(850, 0.5), (975, 0.375), (1060, 0.25), (1150, 0.25)] {
        assert!(
            (sum[at(ms)] - want).abs() < 0.01,
            "{} ms: {}",
            ms,
            sum[at(ms)]
        );
    }
    assert!(step(sum) < NO_CLICK, "{}", step(sum));
}

#[test]
fn each_clip_keeps_its_own_tracks_during_a_mix() {
    let mut rig = Rig::new(&[0.5, 0.25], &[0.125, 0.0625]);
    rig.cue_and_play(serde_json::json!({"audio_tracks": [0]}));
    let mut next = mix(200);
    next["audio_tracks"] = serde_json::json!([1]);
    rig.queue(next);
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(70, &mut out);
    let [sum, first, second] = out;
    let near = |v: f32, want: f32| (v - want).abs() < 0.005;
    for (ms, old, new) in [
        (850, 0.5, 0.0),
        (950, 0.375, 0.015625),
        (1000, 0.25, 0.03125),
        (1150, 0.0, 0.0625),
    ] {
        assert!(near(sum[at(ms)], old + new), "{} ms: {}", ms, sum[at(ms)]);
        assert!(near(first[at(ms)], old), "{} ms: {}", ms, first[at(ms)]);
        assert!(near(second[at(ms)], new), "{} ms: {}", ms, second[at(ms)]);
    }
}

#[test]
fn a_mix_from_1x_to_half_speed_fades_out_over_its_duration() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.cue_and_play(serde_json::json!({}));
    let mut next = mix(200);
    next["speed"] = serde_json::json!(0.5);
    rig.queue(next);
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(70, &mut out);
    for o in &out[..2] {
        for (ms, want) in [
            (850, 0.5),
            (950, 0.375),
            (1000, 0.25),
            (1050, 0.125),
            (1150, 0.0),
        ] {
            assert!((o[at(ms)] - want).abs() < 0.01, "{} ms: {}", ms, o[at(ms)]);
        }
        assert!(step(o) < NO_CLICK, "{}", step(o));
    }
}

/// Queue a clip of 100 ms and one after it, both with a 400 ms mix.
fn queue_a_short_clip_and_another(rig: &Rig) {
    let mut short = mix(400);
    short["out"] = serde_json::json!({"t": (BASE + 20 * S + S / 10).to_string()});
    rig.queue(short);
    let mut after = mix(400);
    after["in"] = serde_json::json!({"t": (BASE + 25 * S).to_string()});
    after["out"] = serde_json::json!({"t": (BASE + 26 * S).to_string()});
    rig.queue(after);
}

#[test]
fn a_clip_shorter_than_its_transitions_has_them_one_after_the_other() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.c = Some(source(&[0.125]));
    rig.cue_and_play(serde_json::json!({}));
    queue_a_short_clip_and_another(&rig);
    // The reads of the third clip's transition get its own source.
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(50, &mut out);
    rig.read = Some((source(&[0.25]), source(&[0.125])));
    rig.run(90, &mut out);
    let sum = &out[0];
    for (ms, want) in [(700, 0.5), (1000, 0.375), (1250, 0.1875), (1500, 0.125)] {
        assert!(
            (sum[at(ms)] - want).abs() < 0.01,
            "{} ms: {}",
            ms,
            sum[at(ms)]
        );
    }
    assert!(step(sum) < NO_CLICK, "{}", step(sum));
}

#[test]
fn a_transition_past_a_clip_whose_own_was_not_read_ends_without_a_click() {
    let mut rig = Rig::new(&[0.5], &[0.25]);
    rig.c = Some(source(&[0.125]));
    rig.no_later_reads = true;
    rig.cue_and_play(serde_json::json!({}));
    queue_a_short_clip_and_another(&rig);
    let mut out: [Vec<f32>; 3] = Default::default();
    rig.run(90, &mut out);
    let sum = &out[0];
    assert!((sum[at(1120)] - 0.125).abs() < 0.01, "{}", sum[at(1120)]);
    assert!(step(sum) < NO_CLICK, "{}", step(sum));
}

#[test]
fn a_read_given_up_does_not_replace_a_newer_one() {
    let need = |seq: u64, start: i64| Need {
        out_tai: BASE + 3 * S,
        next: Arc::new(QueueItem {
            seq,
            start,
            end: start + S,
            speed: 1.0,
            end_action: Default::default(),
            client_ref: None,
            source: None,
            tracks: None,
            transition: None,
            fade_out_ms: 0,
            video_transition: None,
            video_fade_out: None,
        }),
    };
    let mut live = LiveTransitions::default();
    assert!(live.want(&need(1, BASE + 20 * S), "a", 0));
    let (release, held_back) = std::sync::mpsc::channel::<()>();
    let old = live
        .request
        .as_mut()
        .unwrap()
        .ask(0, move || {
            let _ = held_back.recv();
            Some((source(&[0.1]), source(&[0.1])))
        })
        .unwrap();
    // The queued clip is replaced while its audio is read.
    assert!(live.want(&need(2, BASE + 25 * S), "a", 0));
    let newer = source(&[0.2]);
    let store = Arc::clone(&newer.store);
    live.request
        .as_mut()
        .unwrap()
        .ask(0, move || Some((newer.clone(), newer)))
        .unwrap()
        .join()
        .unwrap();
    live.collect();
    // The old read finishes last.
    release.send(()).unwrap();
    old.join().unwrap();
    live.collect();
    let held = live.request.as_ref().unwrap().held.as_ref().expect("read");
    assert!(Arc::ptr_eq(&held.1.store, &store));
}

/// The amplitude of `hz` on the left channel, per block of 100 ms.
fn blocks(heard: &Heard, hz: u32) -> Vec<f64> {
    let x: Vec<f32> = heard
        .iter()
        .flat_map(|(_, s)| s.iter().step_by(CHANNELS).copied())
        .collect();
    let (whole, _) = x.as_chunks::<4_800>();
    whole
        .iter()
        .map(|block| {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (n, v) in block.iter().enumerate() {
                let w = std::f64::consts::TAU * hz as f64 * n as f64 / 48_000.0;
                re += *v as f64 * w.cos();
                im += *v as f64 * w.sin();
            }
            2.0 * re.hypot(im) / block.len() as f64
        })
        .collect()
}

/// Each jump in the PTS of what an output gave, which [`blocks`] joins up: the
/// block it falls in and its length.
fn holes(heard: &Heard) -> Vec<String> {
    let mut samples = 0;
    let mut end: Option<i64> = None;
    let mut holes = Vec::new();
    for (pts, buffer) in heard {
        let pts = *pts as i64;
        // Over 1 ms: more than the rounding of a PTS.
        if let Some(by) = end.map(|end| pts - end).filter(|by| by.abs() > 1_000_000) {
            let ms = by as f64 / 1e6;
            holes.push(format!("block {}: {:.0} ms", samples / 4_800, ms));
        }
        let frames = buffer.len() / CHANNELS;
        samples += frames;
        end = Some(pts + frames as i64 * S / 48_000);
    }
    holes
}

/// A jump is reported with the block of the joined samples it falls in.
#[test]
fn a_hole_is_reported_with_the_block_it_falls_in() {
    let buffer = vec![0.0; N * CHANNELS];
    let heard: Heard = [0, 1, 2, 3, 4, 5, 46]
        .into_iter()
        .map(|tick| (tick * PERIOD_NS as u64, buffer.clone()))
        .collect();
    assert_eq!(holes(&heard), ["block 1: 800 ms"]);
}

/// The blocks in which both tones are heard.
fn both(a: &[f64], b: &[f64]) -> usize {
    a.iter()
        .zip(b)
        .filter(|(a, b)| **a > 0.04 && **b > 0.04)
        .count()
}

/// The real player, its tick loop and reads: a mix from a clip of one source
/// into a queued clip of another, each with a track of its own.
#[test]
fn a_player_mixes_two_sources_each_with_its_own_tracks() {
    gst::init().unwrap();
    // Tracks 0 and 1 of the two sources.
    const A: [u32; 2] = [500, 900];
    const B: [u32; 2] = [2100, 2500];
    let root = tempfile::tempdir().unwrap();
    if !audio_available()
        || write_source(root.path(), "a", &[(2, A[0]), (2, A[1])]).is_none()
        || write_source(root.path(), "b", &[(2, B[0]), (2, B[1])]).is_none()
    {
        skip_for_missing_elements("the AAC, x264 and TS elements");
        return;
    }
    let flow_id = uuid::Uuid::new_v4();
    let st = |s: &str| PropertyValue::String(s.to_string());
    let properties: HashMap<String, PropertyValue> = [
        ("_media_path", st(root.path().to_str().unwrap())),
        ("_flow_id", st(&flow_id.to_string())),
        (SOURCE_PROPERTY, st("a")),
        (GROUP_PROPERTY, st("g")),
        (AUDIO_PROPERTY, PropertyValue::Bool(true)),
        (AUDIO_OUT_TRACKS_PROPERTY, PropertyValue::UInt(2)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let threads = SessionThreadConfig::new();
    let built = build("mix", &properties, threads).unwrap();
    let pipeline = gst::Pipeline::new();
    let mut elements = HashMap::new();
    for (id, e) in &built.elements {
        pipeline.add(e).unwrap();
        elements.insert(id.clone(), e.clone());
    }
    for (a, b) in &built.internal_links {
        elements[&a.element_id]
            .link_pads(
                a.pad_name.as_deref(),
                &elements[&b.element_id],
                b.pad_name.as_deref(),
            )
            .unwrap();
    }
    let vsink = gst_app::AppSink::builder()
        .sync(false)
        .max_buffers(2)
        .drop(true)
        .build();
    pipeline.add(&vsink).unwrap();
    elements["mix:video_out"].link(&vsink).unwrap();
    // `audio_out`, then the track pads.
    let sinks: Vec<gst_app::AppSink> = ["audio_out", "audio_out_0", "audio_out_1"]
        .into_iter()
        .map(|pad| {
            let sink = gst_app::AppSink::builder().sync(false).build();
            pipeline.add(&sink).unwrap();
            elements[&format!("mix:{}", pad)].link(&sink).unwrap();
            sink
        })
        .collect();
    let bus = pipeline.bus().unwrap();
    let handler = (built.bus_message_handler.unwrap())(
        &bus,
        flow_id,
        crate::events::EventBroadcaster::default(),
    );
    pipeline.set_state(gst::State::Playing).unwrap();
    vsink
        .try_pull_sample(gst::ClockTime::from_seconds(20))
        .expect("a first picture");

    let tl = crate::blocks::builtin::mediaplayer::replay::timeline::get_or_create(flow_id, "g");
    let t = |s: i64| serde_json::json!({"t": (SOURCE_BASE + s * S).to_string()});
    let command = |json: serde_json::Value| parse_command(json).expect("parses");
    tl.apply(command(serde_json::json!({"cmd": "cue",
        "in": t(5), "out": t(10), "audio_tracks": [0]})))
        .expect("cue");
    let queued = command(serde_json::json!({"cmd": "cue_next",
        "in": t(20), "out": t(30), "source": "b", "block": "mix", "audio_tracks": [1],
        "transition": {"type": "mix", "duration_ms": 1600, "curve": "linear"}}));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(tl.apply_reading(queued))
        .expect("cue_next");
    // (late ticks, misses)
    let behind = || -> (u64, u64) {
        tl.diagnostics()
            .angles
            .iter()
            .fold((0, 0), |(l, m), a| (l + a.late_ticks, m + a.misses))
    };
    let (late_before, misses_before) = behind();
    tl.apply(command(serde_json::json!({"cmd": "play"})))
        .expect("play");

    let started = Instant::now();
    while tl.cursor_item_now().map(|(_, seq)| seq) != Some(1) {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the queued clip did not start"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_secs(2));
    let heard: Vec<Heard> = sinks.iter().map(drain).collect();
    let (late_after, misses_after) = behind();
    pipeline.set_state(gst::State::Null).unwrap();
    bus.disconnect(handler);

    // To tell a slow runner from a mix the player cut short (#1755).
    let (late, misses) = (late_after - late_before, misses_after - misses_before);
    let jumps: Vec<Vec<String>> = heard.iter().map(holes).collect();
    let report = format!(
        "late_ticks={late}, misses={misses}, \
         PTS jumps in [audio_out, track 0, track 1]: {jumps:?}"
    );
    if late + misses > 0 || jumps.iter().any(|j| !j.is_empty()) {
        // Not `eprintln!`: libtest would keep it from a passing test's log.
        writeln!(std::io::stderr(), "live two-source mix: {report}").unwrap();
    }

    let [sum, first, second] = &heard[..] else {
        panic!("three outputs");
    };
    // About 1 s of the 1.6 s mix has both above a fifth of their level; a cut
    // has both in one block at most.
    let (old, new) = (blocks(sum, A[0]), blocks(sum, B[1]));
    assert!(both(&old, &new) >= 5, "{report}\n{:?} {:?}", old, new);
    for hz in [A[1], B[0]] {
        let levels = blocks(sum, hz);
        assert!(levels.iter().all(|v| *v < 0.03), "{} Hz: {:?}", hz, levels);
    }
    let (old, new) = (blocks(first, A[0]), blocks(second, B[1]));
    assert!(both(&old, &new) >= 5, "{report}\n{:?} {:?}", old, new);
    assert!(blocks(first, B[1]).iter().all(|v| *v < 0.03));
    assert!(blocks(second, A[0]).iter().all(|v| *v < 0.03));
}

/// How much of the two clips is taken from the real player: 2 s of the cue,
/// then 1 s of the queued clip.
const PLAYED_NS: i64 = 3 * S;

/// What the real player gave from the tick play started on.
struct Played {
    /// `audio_out` and the pictures on an export's layout: sample 0 and
    /// PTS 0 are that tick. A sample no buffer brought is NaN.
    out: Export,
    /// `item_started` and `ended`: the event, its ref and its `at`.
    events: Vec<(&'static str, Option<String>, ReplayInstant)>,
    /// Ticks the player's loop woke too late for, while playing.
    late_ticks: u64,
    /// Ticks with no picture for their time, while playing.
    misses: u64,
}

impl Played {
    /// Whether all the audio [`Export::tone`] reads at `ms` came.
    fn has_audio_at(&self, ms: usize) -> bool {
        self.out.audio[(ms - 10) * 48..(ms + 10) * 48]
            .iter()
            .all(|v| v.is_finite())
    }

    /// Late ticks and missed pictures: above zero, the runner fell behind.
    fn behind(&self) -> u64 {
        self.late_ticks + self.misses
    }

    /// Each stretch no audio buffer brought, in samples from the tick play
    /// started on, the end excluded.
    fn gaps(&self) -> Vec<Range<usize>> {
        let mut gaps: Vec<Range<usize>> = Vec::new();
        for (i, v) in self.out.audio.iter().enumerate() {
            if v.is_finite() {
                continue;
            }
            match gaps.last_mut() {
                Some(gap) if gap.end == i => gap.end += 1,
                _ => gaps.push(i..i + 1),
            }
        }
        gaps
    }

    /// What attempt `n` of [`play`] saw, to tell a slow runner from a fault in
    /// playback (#1751).
    fn report(&self, n: usize) -> String {
        let ms = |sample: usize| sample as f64 / 48.0;
        let gaps: Vec<String> = self
            .gaps()
            .into_iter()
            .map(|gap| format!("{:.2}..{:.2}", ms(gap.start), ms(gap.end)))
            .collect();
        format!(
            "attempt {}: behind={} (late_ticks={}, misses={}), audio gaps in ms after play: [{}]",
            n,
            self.behind(),
            self.late_ticks,
            self.misses,
            gaps.join(", ")
        )
    }
}

/// The real player, its tick loop and reads: cue [1 s, 3 s) of source "a",
/// queue [1 s, 2 s) of source "b" with `extra` in the `cue_next`, and play
/// from a tick, so that the boundary is 2 s after it.
fn play_once(root: &Path, extra: &serde_json::Value) -> Played {
    let flow_id = uuid::Uuid::new_v4();
    let st = |s: &str| PropertyValue::String(s.to_string());
    let properties: HashMap<String, PropertyValue> = [
        ("_media_path", st(root.to_str().unwrap())),
        ("_flow_id", st(&flow_id.to_string())),
        (SOURCE_PROPERTY, st("a")),
        (GROUP_PROPERTY, st("g")),
        (AUDIO_PROPERTY, PropertyValue::Bool(true)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let built = build("levels", &properties, SessionThreadConfig::new()).unwrap();
    let pipeline = gst::Pipeline::new();
    let mut elements = HashMap::new();
    for (id, e) in &built.elements {
        pipeline.add(e).unwrap();
        elements.insert(id.clone(), e.clone());
    }
    for (a, b) in &built.internal_links {
        elements[&a.element_id]
            .link_pads(
                a.pad_name.as_deref(),
                &elements[&b.element_id],
                b.pad_name.as_deref(),
            )
            .unwrap();
    }
    let vsink = gst_app::AppSink::builder().sync(false).build();
    let asink = gst_app::AppSink::builder().sync(false).build();
    pipeline.add(&vsink).unwrap();
    pipeline.add(&asink).unwrap();
    elements["levels:video_out"].link(&vsink).unwrap();
    elements["levels:audio_out"].link(&asink).unwrap();
    let bus = pipeline.bus().unwrap();
    let handler = (built.bus_message_handler.unwrap())(
        &bus,
        flow_id,
        crate::events::EventBroadcaster::default(),
    );
    pipeline.set_state(gst::State::Playing).unwrap();

    let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
    // A picture's (PTS, source TAI).
    let picture = |wait: gst::ClockTime| {
        vsink.try_pull_sample(wait).map(|s| {
            let b = s.buffer().unwrap();
            let tai = b
                .iter_meta::<gst::ReferenceTimestampMeta>()
                .find(|m| m.reference().can_intersect(&tai_caps))
                .map(|m| m.timestamp().nseconds())
                .unwrap();
            (b.pts().unwrap().nseconds() as i64, tai)
        })
    };
    picture(gst::ClockTime::from_seconds(20)).expect("a first picture");
    let tl = crate::blocks::builtin::mediaplayer::replay::timeline::get_or_create(flow_id, "g");
    let mut events = tl.subscribe();
    let t = |s: i64| serde_json::json!({"t": (SOURCE_BASE + s * S).to_string()});
    let command = |json: serde_json::Value| parse_command(json).expect("parses");
    tl.apply(command(serde_json::json!({"cmd": "cue",
        "in": t(1), "out": t(3), "client_ref": "a"})))
        .expect("cue");
    let started = Instant::now();
    loop {
        let shown = picture(gst::ClockTime::from_seconds(5));
        if shown.is_some_and(|(_, tai)| tai == (SOURCE_BASE + S) as u64) {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the cue's in point was not shown"
        );
    }
    let mut next = serde_json::json!({"cmd": "cue_next",
        "in": t(1), "out": t(2), "source": "b", "client_ref": "b"});
    for (k, v) in extra.as_object().expect("an object") {
        next[k] = v.clone();
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(tl.apply_reading(command(next)))
        .expect("cue_next");
    // (late ticks, misses)
    let behind = || -> (u64, u64) {
        tl.diagnostics()
            .angles
            .iter()
            .fold((0, 0), |(l, m), a| (l + a.late_ticks, m + a.misses))
    };
    let (late_before, misses_before) = behind();
    let tick = 40_000_000;
    let play_rt = tick_rt(tl.now_rt() / tick + 10, 25, 1);
    tl.apply_at(command(serde_json::json!({"cmd": "play"})).command, play_rt)
        .expect("play");
    assert!(
        tl.now_rt() < play_rt,
        "the runner took over 0.4 s to apply play"
    );

    let end = play_rt + PLAYED_NS;
    let first = audio::sample_of(play_rt);
    let mut heard = vec![f32::NAN; audio::sample_of(PLAYED_NS) as usize];
    let mut peak = 0.0f32;
    let mut pictures = Vec::new();
    let mut seen = Vec::new();
    let (mut video_done, mut audio_done) = (false, false);
    let started = Instant::now();
    // Until both outputs are past the end and all three events are here.
    while !(video_done && audio_done && seen.len() >= 3) {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "not played out: video {}, audio {}, events {:?}",
            video_done,
            audio_done,
            seen
        );
        std::thread::sleep(Duration::from_millis(20));
        while let Some((pts, tai)) = picture(gst::ClockTime::ZERO) {
            video_done |= pts >= end;
            if (play_rt..end).contains(&pts) {
                pictures.push(((pts - play_rt) as u64, tai));
            }
        }
        for (pts, samples) in drain(&asink) {
            audio_done |= pts as i64 >= end;
            let at = audio::sample_of(pts as i64) - first;
            for (i, frame) in samples.as_chunks::<CHANNELS>().0.iter().enumerate() {
                let slot = usize::try_from(at + i as i64)
                    .ok()
                    .and_then(|n| heard.get_mut(n));
                if let Some(slot) = slot {
                    *slot = frame[0];
                    peak = peak.max(frame[0].abs()).max(frame[1].abs());
                }
            }
        }
        while let Ok(ev) = events.try_recv() {
            match ev.kind {
                ReplayEventKind::ItemStarted { at, .. } => {
                    seen.push(("item_started", ev.client_ref, at));
                }
                ReplayEventKind::Ended { at } => seen.push(("ended", ev.client_ref, at)),
                ReplayEventKind::SourceFailed { error, .. } => panic!("switch failed: {}", error),
                _ => {}
            }
        }
    }
    let (late_after, misses_after) = behind();
    pipeline.set_state(gst::State::Null).unwrap();
    bus.disconnect(handler);
    Played {
        out: Export {
            video: pictures,
            audio: heard,
            peak,
        },
        events: seen,
        late_ticks: late_after - late_before,
        misses: misses_after - misses_before,
    }
}

/// [`play_once`], again while the runner fell behind or the audio read at
/// `points` has a gap, three times at most. An attempt that fell behind or has
/// a gap anywhere is reported.
fn play(root: &Path, extra: &serde_json::Value, points: &[usize]) -> Played {
    play_reported(root, extra, points).0
}

/// [`play`], with the reports of all its attempts.
fn play_reported(root: &Path, extra: &serde_json::Value, points: &[usize]) -> (Played, String) {
    let mut attempts = Vec::new();
    loop {
        let played = play_once(root, extra);
        let report = played.report(attempts.len() + 1);
        if played.behind() > 0 || !played.gaps().is_empty() {
            // Not `eprintln!`: libtest would keep it from a passing test's log.
            writeln!(std::io::stderr(), "live playback {extra}, {report}").unwrap();
        }
        attempts.push(report);
        let missing: Vec<usize> = points
            .iter()
            .copied()
            .filter(|ms| !played.has_audio_at(*ms))
            .collect();
        if (played.behind() == 0 && missing.is_empty()) || attempts.len() == 3 {
            assert!(
                missing.is_empty(),
                "audio is missing at {:?} ms with {}\n{}",
                missing,
                extra,
                attempts.join("\n")
            );
            return (played, attempts.join("\n"));
        }
    }
}

/// The report of an attempt has its counts and each gap's start and end, one
/// at the very end of what was played too.
#[test]
fn an_attempt_reports_where_its_audio_is_missing() {
    let mut audio = vec![0.0; 480];
    audio[48..72].fill(f32::NAN);
    audio[432..].fill(f32::NAN);
    let played = Played {
        out: Export {
            video: Vec::new(),
            audio,
            peak: 0.0,
        },
        events: Vec::new(),
        late_ticks: 2,
        misses: 1,
    };
    assert_eq!(
        played.report(1),
        "attempt 1: behind=3 (late_ticks=2, misses=1), \
         audio gaps in ms after play: [1.00..1.50, 9.00..10.00]"
    );
}

/// Why `played` does not have the levels of `exported`: `None` when each tone,
/// as a gain of its amplitude in `tones`, is within 0.08 of the export's at
/// every point. Else the first that is not, then the gains of every tone at
/// every point.
///
/// Past the boundary the outgoing clip is heard from the join only. Its tone
/// gone with the incoming one at full level is a cut: there was no join, or it
/// was dropped. The audio of a join is read on a thread of its own, which
/// [`Played::behind`] does not count. The incoming tone as exported with the
/// outgoing one gone is a join without the outgoing audio.
fn levels_differ(
    played: &Export,
    exported: &Export,
    tones: [(f64, f64); 2],
    points: &[usize],
    what: &str,
) -> Option<String> {
    let mut first = None;
    let mut table = Vec::new();
    for &ms in points {
        for (hz, reference) in tones {
            let got = played.tone(ms, hz) / reference;
            let want = exported.tone(ms, hz) / reference;
            let row = format!(
                "{} Hz at {} ms has gain {:.3} played, {:.3} exported",
                hz, ms, got, want
            );
            let close = (got - want).abs() <= 0.08;
            if !close && first.is_none() {
                first = Some(row.clone());
            }
            table.push(row);
        }
    }
    let (row, table) = (first?, table.join("\n"));
    Some(format!("{what}: {row}\nevery point:\n{table}"))
}

/// The failure of the levels names the first point that differs and has both
/// tones at every point, those that agree too.
#[test]
fn a_difference_in_levels_reports_every_point() {
    fn export(amplitude: fn(usize) -> f64) -> Export {
        let sample = |i: usize| {
            let turn = std::f64::consts::TAU * HZ_A * i as f64 / 48_000.0;
            (amplitude(i) * turn.sin()) as f32
        };
        Export {
            video: Vec::new(),
            audio: (0..4800).map(sample).collect(),
            peak: 0.5,
        }
    }
    let exported = export(|_| 0.5);
    // Silent from 50 ms on.
    let played = export(|i| if i < 2400 { 0.5 } else { 0.0 });
    let tones = [(HZ_A, 0.5), (HZ_B, 0.5)];
    assert_eq!(
        levels_differ(&exported, &exported, tones, &[20, 80], "same"),
        None
    );
    assert_eq!(
        levels_differ(&played, &exported, tones, &[20, 80], "cut").as_deref(),
        Some(
            "cut: 440 Hz at 80 ms has gain 0.000 played, 1.000 exported\n\
             every point:\n\
             440 Hz at 20 ms has gain 1.000 played, 1.000 exported\n\
             880 Hz at 20 ms has gain 0.000 played, 0.000 exported\n\
             440 Hz at 80 ms has gain 0.000 played, 1.000 exported\n\
             880 Hz at 80 ms has gain 0.000 played, 0.000 exported"
        )
    );
}

/// The same two clips of two sources give the same levels played and
/// exported. Both are laid out from the start of the first clip (the export's
/// sample 0, the tick `play` was applied on), so the boundary is at 2000 ms in
/// both. Tolerance: each clip's gain within 0.08 of the export's, which is
/// what the export's own levels are checked to.
#[test]
fn a_player_and_an_export_give_the_same_levels() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let root = root.path();
    // (ms, gain of the outgoing clip, of the incoming one)
    type Levels = [(usize, f64, f64); 3];
    #[rustfmt::skip]
    let cases: [(&str, i64, Levels); 5] = [
        ("mix",      0,   [(1920, 0.988, 0.156), (2000, 0.707, 0.707), (2080, 0.156, 0.988)]),
        ("fade_in",  0,   [(1920, 0.0, 0.1),     (2000, 0.0, 0.5),     (2080, 0.0, 0.9)]),
        ("fade_out", 0,   [(1920, 0.9, 0.0),     (2000, 0.5, 0.0),     (2080, 0.1, 0.0)]),
        ("v_fade",   0,   [(1920, 0.8, 0.0),     (2000, 0.0, 0.0),     (2080, 0.0, 0.8)]),
        ("mix",      150, [(2070, 0.988, 0.156), (2150, 0.707, 0.707), (2230, 0.156, 0.988)]),
    ];
    for (kind, offset_ms, levels) in cases {
        let what = format!("{} at offset {} ms", kind, offset_ms);
        let transition = serde_json::json!({"type": kind, "duration_ms": 200,
            "offset_ms": offset_ms, "curve": "equal_power"});
        let exported = export(
            root,
            &format!(
                r#"[{{"in": "1800000001:0", "out": "1800000003:0"}},
                    {{"in": "1800000001:0", "out": "1800000002:0", "source": "b",
                      "transition": {transition}}}]"#
            ),
        );
        // Where each clip plays alone, then the transition.
        let points = [1500, 2500, levels[0].0, levels[1].0, levels[2].0];
        let extra = serde_json::json!({ "transition": transition });
        let (played, attempts) = play_reported(root, &extra, &points);
        let (a, b) = (exported.tone(1500, HZ_A), exported.tone(2500, HZ_B));
        assert!(a > 0.3 && b > 0.3, "{what}: tones {a} and {b}");
        for (ms, old, new) in levels {
            exported.assert_gain(ms, HZ_A, a, old, &what);
            exported.assert_gain(ms, HZ_B, b, new, &what);
        }
        let tones = [(HZ_A, a), (HZ_B, b)];
        if let Some(difference) = levels_differ(&played.out, &exported, tones, &points, &what) {
            panic!("{difference}\n{attempts}");
        }
    }
}

/// A transition changes the audio only: the pictures shown on each tick and
/// the times of `item_started` and `ended` are those without one. The sources
/// have B-frames.
#[test]
fn a_transition_leaves_the_pictures_and_the_events_as_they_are() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let root = root.path();
    let points = [1950];
    let plain = play(root, &serde_json::json!({}), &points);
    let extra = serde_json::json!({"transition":
        {"type": "mix", "duration_ms": 200, "curve": "equal_power"}});
    let mixed = play(root, &extra, &points);
    // The second run did have the transition.
    let (without, with) = (plain.out.tone(1950, HZ_B), mixed.out.tone(1950, HZ_B));
    assert!(without < 0.03 && with > 0.1, "{} and {}", without, with);

    // 75 ticks; one a late runner skipped is in neither comparison.
    let pictures: BTreeMap<u64, u64> = plain.out.video.iter().copied().collect();
    let mut common = 0;
    for (pts, tai) in &mixed.out.video {
        if let Some(want) = pictures.get(pts) {
            common += 1;
            assert_eq!(tai, want, "the picture {} ns after play", pts);
        }
    }
    assert!(common >= 65, "only {} pictures to compare", common);

    assert_eq!(mixed.events, plain.events);
    let what: Vec<(&str, Option<&str>)> = plain
        .events
        .iter()
        .map(|(event, client_ref, _)| (*event, client_ref.as_deref()))
        .collect();
    assert_eq!(
        what,
        [
            ("ended", Some("a")),
            ("item_started", Some("b")),
            ("ended", Some("b")),
        ]
    );
}
