use super::*;
use crate::blocks::builtin::mediaplayer::replay::audio::{AudioClip, AudioOut, Want};

/// The boundary of these tests: 5 s into the output.
const B: i64 = 240_000;
const MS: i64 = RATE / 1000;

fn spec(kind: ReplayTransitionType, duration_ms: i64) -> ReplayTransition {
    ReplayTransition {
        kind,
        duration_ms,
        alignment: ReplayTransitionAlignment::Centred,
        offset_ms: 0,
        curve: ReplayTransitionCurve::EqualPower,
    }
}

fn side(speed: f64, media: i64) -> Side {
    Side { speed, media }
}

/// A 1x clip with all the media a transition can ask for.
fn plenty() -> Side {
    side(1.0, 10 * RATE)
}

fn plan(t: &ReplayTransition, outgoing: Side, incoming: Side) -> Plan {
    Plan::new(Some(t), B, outgoing, incoming, 0)
}

/// Ten seconds of audio from sample 0, one track per generator.
fn store(tracks: &[&dyn Fn(usize) -> f32]) -> Arc<AudioStore> {
    let mut store = AudioStore::default();
    for (track, sample) in tracks.iter().enumerate() {
        let data: Vec<f32> = (0..10 * RATE as usize)
            .flat_map(|i| [sample(i); CHANNELS])
            .collect();
        store.insert(AudioClip {
            track,
            seg: 0,
            start: 0,
            data: Arc::new(data),
        });
    }
    Arc::new(store)
}

fn clip(store: &Arc<AudioStore>, mask: TrackMask) -> Option<ClipAudio> {
    Some(ClipAudio {
        store: Arc::clone(store),
        mask,
        at_boundary: B,
    })
}

/// The join's left channel over `[from, to)`, shaped over silence.
fn render(join: &Join, from: i64, to: i64) -> Vec<f32> {
    let mut buf = vec![0.0f32; (to - from) as usize * CHANNELS];
    join.apply(from, &mut buf);
    buf.iter().step_by(CHANNELS).copied().collect()
}

fn assert_gains(p: &Plan, s: i64, want: (f32, f32), what: &str) {
    let got = p.gains(s);
    assert!(
        (got.0 - want.0).abs() < 0.01 && (got.1 - want.1).abs() < 0.01,
        "{} at {}: gains {:?}, want {:?}",
        what,
        s - B,
        got,
        want
    );
}

#[test]
fn each_type_has_its_levels_at_start_middle_and_end_of_200_ms() {
    use ReplayTransitionType::*;
    let (start, mid, last) = (B - 100 * MS, B - 1, B + 100 * MS - 1);
    let half = std::f32::consts::FRAC_1_SQRT_2;
    for (kind, levels) in [
        (Mix, [(1.0, 0.0), (half, half), (0.0, 1.0)]),
        (FadeIn, [(1.0, 0.0), (0.0, 0.5), (0.0, 1.0)]),
        (FadeOut, [(1.0, 0.0), (0.5, 0.0), (0.0, 0.0)]),
        (VFade, [(1.0, 0.0), (0.0, 0.0), (0.0, 1.0)]),
    ] {
        let p = plan(&spec(kind, 200), plenty(), plenty());
        assert_eq!(p.start(), start, "{:?} starts", kind);
        for (s, want) in [start, mid, last].into_iter().zip(levels) {
            assert_gains(&p, s, want, &format!("{:?}", kind));
        }
    }
    // A fade-out's incoming clip starts at the end, with the 5 ms fade.
    let p = plan(&spec(FadeOut, 200), plenty(), plenty());
    assert_gains(&p, last + CUT, (0.0, 1.0), "after a fade-out");
    // A cut switches at the boundary, whatever its duration says.
    let p = plan(&spec(Cut, 200), plenty(), plenty());
    assert_eq!((p.start(), p.end()), (B, B + CUT));
    assert_gains(&p, start, (1.0, 0.0), "before a cut");
    assert_gains(&p, B + CUT / 2 - 1, (0.5, 0.5), "in a cut");
    assert_gains(&p, last, (0.0, 1.0), "after a cut");
}

#[test]
fn a_linear_mix_adds_to_one() {
    let mut t = spec(ReplayTransitionType::Mix, 200);
    t.curve = ReplayTransitionCurve::Linear;
    let p = plan(&t, plenty(), plenty());
    for s in p.start()..p.end() {
        let (o, i) = p.gains(s);
        assert!((o + i - 1.0).abs() < 1e-5, "{} + {} at {}", o, i, s);
    }
}

/// White noise in [-0.5, 0.5].
fn noise(seed: u32) -> Vec<f32> {
    let mut x = seed;
    (0..10 * RATE as usize)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 8) as f32 / (1u32 << 24) as f32 - 0.5
        })
        .collect()
}

#[test]
fn an_equal_power_mix_of_unrelated_signals_keeps_the_level() {
    let (a, b) = (noise(1), noise(987_654));
    let p = plan(&spec(ReplayTransitionType::Mix, 2000), plenty(), plenty());
    let (old, new) = (store(&[&|i| a[i]]), store(&[&|i| b[i]]));
    let join = Join::new(
        p,
        B,
        0,
        clip(&old, TrackMask::ALL),
        clip(&new, TrackMask::ALL),
    );
    let mix = render(&join, p.start(), p.end());
    let rms = |x: &[f32]| {
        let power: f32 = x.iter().map(|v| v * v).sum();
        (power / x.len() as f32).sqrt()
    };
    let level = rms(&a);
    for (n, window) in mix.as_chunks::<960>().0.iter().enumerate() {
        let db = 20.0 * (rms(window.as_slice()) / level).log10();
        assert!(db.abs() <= 1.0, "{} dB in window {}", db, n);
    }
}

#[test]
fn alignment_and_offset_place_the_transition() {
    use ReplayTransitionAlignment::*;
    let len = 200 * MS;
    for (alignment, offset_ms, from) in [
        (Centred, 0, B - len / 2),
        (Start, 0, B),
        (End, 0, B - len),
        (Centred, -500, B - len / 2 - 500 * MS),
        (Centred, 500, B - len / 2 + 500 * MS),
    ] {
        let mut t = spec(ReplayTransitionType::Mix, 200);
        t.alignment = alignment;
        t.offset_ms = offset_ms;
        let p = plan(&t, plenty(), plenty());
        assert_eq!(
            (p.start(), p.end()),
            (from, from + len),
            "{:?} {}",
            alignment,
            offset_ms
        );
    }
    for offset_ms in [-500, 500] {
        let mut t = spec(ReplayTransitionType::Cut, 0);
        t.offset_ms = offset_ms;
        let p = plan(&t, plenty(), plenty());
        let at = B + offset_ms * MS;
        assert_eq!((p.start(), p.end()), (at, at + CUT), "cut {}", offset_ms);
    }
}

/// A late cut: the outgoing clip goes on past the boundary, where the
/// incoming one already plays in the player.
#[test]
fn a_late_cut_keeps_the_outgoing_clip_past_the_boundary() {
    let mut t = spec(ReplayTransitionType::Cut, 0);
    t.offset_ms = 500;
    let p = plan(&t, plenty(), plenty());
    let (old, new) = (store(&[&|_| 0.25]), store(&[&|_| 0.5]));
    let join = Join::new(
        p,
        B,
        0,
        clip(&old, TrackMask::ALL),
        clip(&new, TrackMask::ALL),
    );
    let out = render(&join, B, B + 600 * MS);
    assert_eq!(out[0], 0.25);
    assert_eq!(out[500 * MS as usize - 1], 0.25);
    // The last sample of the cut: the join ends after it.
    assert_eq!(out[500 * MS as usize + CUT as usize - 1], 0.5);
}

#[test]
fn a_clip_not_at_1x_is_silent_and_the_other_fades() {
    let t = spec(ReplayTransitionType::Mix, 200);
    // The silent clip's media limits nothing.
    let p = plan(&t, plenty(), side(0.5, 0));
    assert_eq!(p.end() - p.start(), 200 * MS);
    let half = std::f32::consts::FRAC_1_SQRT_2;
    assert_gains(&p, B - 1, (half, 0.0), "into slow motion");
    let p = plan(&t, side(0.5, 0), plenty());
    assert_eq!(p.end() - p.start(), 200 * MS);
    assert_gains(&p, B - 1, (0.0, half), "out of slow motion");
}

#[test]
fn a_transition_is_shortened_to_the_media_there_is() {
    use ReplayTransitionType::*;
    let short = side(1.0, 50 * MS);
    let span = |p: Plan| (p.start() - B, p.end() - B);
    let mix = spec(Mix, 200);
    assert_eq!(span(plan(&mix, short, plenty())), (-100 * MS, 50 * MS));
    assert_eq!(span(plan(&mix, plenty(), short)), (-50 * MS, 100 * MS));
    // Centred on the boundary, a V fade stays within each clip's own content.
    let mut v = spec(VFade, 400);
    assert_eq!(span(plan(&v, plenty(), short)), (-200 * MS, 200 * MS));
    // Ending or starting there, one side is past its own clip and needs media.
    v.alignment = ReplayTransitionAlignment::End;
    assert_eq!(span(plan(&v, plenty(), short)), (-250 * MS, 0));
    v.alignment = ReplayTransitionAlignment::Start;
    assert_eq!(span(plan(&v, short, plenty())), (0, 250 * MS));
    let fade_out = spec(FadeOut, 200);
    let shortened = (-100 * MS, 50 * MS + CUT);
    assert_eq!(span(plan(&fade_out, short, plenty())), shortened);
    let fade_in = spec(FadeIn, 200);
    assert_eq!(span(plan(&fade_in, plenty(), short)), (-50 * MS, 100 * MS));
    let mut cut = spec(Cut, 0);
    cut.offset_ms = 500;
    assert_eq!(span(plan(&cut, short, plenty())), (50 * MS, 50 * MS + CUT));
    // Nothing on either side: a cut at the boundary.
    let none = side(1.0, 0);
    assert_eq!(span(plan(&mix, none, none)), (0, CUT));
}

#[test]
fn a_transition_never_starts_before_the_one_before_it_ended() {
    let t = spec(ReplayTransitionType::Mix, 2000);
    let p = Plan::new(Some(&t), B, plenty(), plenty(), B - 100 * MS);
    assert_eq!((p.start(), p.end()), (B - 100 * MS, B + 1000 * MS));
    // The one before runs past this whole transition: a cut when it ends.
    let done = B + 1500 * MS;
    let p = Plan::new(Some(&t), B, plenty(), plenty(), done);
    assert_eq!((p.start(), p.end()), (done, done + CUT));
    let p = Plan::new(None, B, plenty(), plenty(), done);
    assert_eq!((p.start(), p.end()), (done, done + CUT));
}

#[test]
fn each_side_of_a_mix_has_its_own_tracks() {
    let mut t = spec(ReplayTransitionType::Mix, 200);
    t.curve = ReplayTransitionCurve::Linear;
    let p = plan(&t, plenty(), plenty());
    let old = store(&[&|_| 0.1, &|_| 0.9]);
    let new = store(&[&|_| 0.7, &|_| 0.3]);
    let join = Join::new(
        p,
        B,
        0,
        clip(&old, TrackMask::of(Some(&[0]))),
        clip(&new, TrackMask::of(Some(&[1]))),
    );
    let out = render(&join, p.start(), p.end());
    for s in [0, out.len() / 2, out.len() - 1] {
        let (o, i) = p.gains(p.start() + s as i64);
        let want = 0.1 * o + 0.3 * i;
        let got = out[s];
        assert!((got - want).abs() < 1e-5, "{} at {}, want {}", got, s, want);
    }
}

#[test]
fn a_mix_of_two_full_scale_clips_stays_within_full_scale() {
    let p = plan(&spec(ReplayTransitionType::Mix, 200), plenty(), plenty());
    let full = store(&[&|_| 1.0]);
    let join = Join::new(
        p,
        B,
        0,
        clip(&full, TrackMask::ALL),
        clip(&full, TrackMask::ALL),
    );
    let peak = |out: &mut AudioOut| {
        let rt = (p.start() + 2400) * 1_000_000_000 / RATE;
        let want = Want {
            source_ns: None,
            active: false,
            tracks: TrackMask::ALL,
        };
        out.chunk_shaped(
            &AudioStore::default(),
            rt,
            100_000_000,
            want,
            |first, buf| join.apply(first, buf),
        )
        .expect("a chunk")
        .samples
        .iter()
        .fold(0.0f32, |m, v| m.max(v.abs()))
    };
    // The mix itself goes over: the output's limiter is what holds it.
    assert!(peak(&mut AudioOut::unlimited()) > 1.3);
    let limited = peak(&mut AudioOut::new());
    assert!((0.99..=1.0).contains(&limited), "peak {}", limited);
}

#[test]
fn fades_start_and_end_in_silence() {
    let mut buf = vec![1.0f32; 100 * CHANNELS];
    let fade = |rising| Fade {
        start: 10,
        end: 60,
        rising,
    };
    assert!(fade(true).apply(0, &mut buf));
    assert_eq!((buf[9 * CHANNELS], buf[10 * CHANNELS]), (1.0, 0.0));
    assert_eq!((buf[35 * CHANNELS], buf[60 * CHANNELS]), (0.5, 1.0));
    buf.fill(1.0);
    assert!(fade(false).apply(0, &mut buf));
    assert_eq!((buf[10 * CHANNELS], buf[59 * CHANNELS]), (49.0 / 50.0, 0.0));
    assert_eq!(buf[60 * CHANNELS], 1.0);
}

#[test]
fn media_beyond_a_boundary_ends_where_the_recording_does() {
    let audio = store(&[&|_| 0.5]);
    let at = 2 * RATE;
    let recorded = [(0, RATE), (RATE, at + 50 * MS)];
    let beyond = |after| media_beyond(&audio, TrackMask::ALL, &recorded, at, after);
    assert_eq!(beyond(true), Some(50 * MS));
    assert_eq!(beyond(false), Some(at));
    assert_eq!(
        media_beyond(&audio, TrackMask::of(Some(&[])), &recorded, at, true),
        None
    );
}
