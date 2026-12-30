//! Audio transitions through the offline export (#1709).
//!
//! Three sources, each a tone of its own, so the level of each clip can be
//! read from the output at any instant.

use super::*;

const A: &str = r#""in": "1800000001:0", "out": "1800000002:0""#;
const B: &str = r#""in": "1800000002:0", "out": "1800000003:0", "source": "b""#;
pub(crate) const HZ_A: f64 = 440.0;
pub(crate) const HZ_B: f64 = 880.0;
const HZ_C: f64 = 1320.0;

/// Sources "a", "b" and "c" at `volume`; `None` without the AAC elements.
pub(crate) fn sources(volume: f64) -> Option<tempfile::TempDir> {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    for (dir, hz) in [("a", 440), ("b", 880), ("c", 1320)] {
        let size = (320, 240);
        if write_av_segments_volume(root.path(), dir, hz, size, (25, 1), &[], volume).is_none() {
            skip_for_missing_elements("the AAC elements");
            return None;
        }
    }
    Some(root)
}

pub(crate) struct Export {
    /// The pictures' (PTS, source TAI).
    pub(crate) video: Vec<(u64, u64)>,
    /// The left channel, sample `i` at `i / 48000` s of output.
    pub(crate) audio: Vec<f32>,
    /// The largest sample of either channel.
    pub(crate) peak: f32,
}

impl Export {
    /// The amplitude of the `hz` tone in the 20 ms around `ms` of output.
    pub(crate) fn tone(&self, ms: usize, hz: f64) -> f64 {
        const N: usize = 960;
        let window = &self.audio[ms * 48 - N / 2..ms * 48 + N / 2];
        let (mut re, mut im, mut weight) = (0.0f64, 0.0f64, 0.0f64);
        for (i, x) in window.iter().enumerate() {
            let turn = std::f64::consts::TAU;
            let w = 0.5 - 0.5 * (turn * i as f64 / N as f64).cos();
            let phase = turn * hz * i as f64 / 48_000.0;
            re += w * *x as f64 * phase.cos();
            im += w * *x as f64 * phase.sin();
            weight += w;
        }
        2.0 * (re * re + im * im).sqrt() / weight
    }

    /// Check the gain of a tone at `ms` against `reference`, its amplitude
    /// where its clip plays alone.
    pub(crate) fn assert_gain(&self, ms: usize, hz: f64, reference: f64, want: f64, what: &str) {
        let got = self.tone(ms, hz) / reference;
        assert!(
            (got - want).abs() <= 0.08,
            "{}: {} Hz at {} ms has gain {:.3}, want {:.3}",
            what,
            hz,
            ms,
            got,
            want
        );
    }

    /// The largest step between neighbouring samples in `[from, to)` ms.
    fn largest_step(&self, from: usize, to: usize) -> f32 {
        self.audio[from * 48..to * 48]
            .windows(2)
            .fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()))
    }
}

/// Export `clips` from the player's source "a" to end of stream.
pub(crate) fn run(root: &std::path::Path, clips: &str) -> Export {
    let OfflineRig {
        pipeline,
        video_sink,
        audio_sink,
        bus,
        handler,
    } = offline_rig(
        "transitions",
        Uuid::new_v4(),
        root,
        "a",
        &[(CLIPS_PROPERTY, st(clips))],
    );
    pipeline.set_state(gst::State::Playing).unwrap();
    // Both outputs are drained at once: each blocks when its queue is full.
    let audio_reader = std::thread::spawn(move || {
        let (mut audio, mut peak) = (Vec::new(), 0.0f32);
        while let Some(s) = audio_sink.try_pull_sample(gst::ClockTime::from_seconds(20)) {
            let b = s.buffer().unwrap();
            let pts = b.pts().unwrap().nseconds();
            assert_eq!(
                (pts * 48_000 + 500_000_000) / 1_000_000_000,
                audio.len() as u64,
                "the audio buffers are not back to back"
            );
            let map = b.map_readable().unwrap();
            for (i, c) in map.as_chunks::<4>().0.iter().enumerate() {
                let x = f32::from_le_bytes(*c);
                peak = peak.max(x.abs());
                if i % 2 == 0 {
                    audio.push(x);
                }
            }
        }
        assert!(audio_sink.is_eos(), "the audio ended without end of stream");
        (audio, peak)
    });
    let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
    let mut video = Vec::new();
    while let Some(s) = video_sink.try_pull_sample(gst::ClockTime::from_seconds(20)) {
        let b = s.buffer().unwrap();
        let tai = b
            .iter_meta::<gst::ReferenceTimestampMeta>()
            .find(|m| m.reference().can_intersect(&tai_caps))
            .map(|m| m.timestamp().nseconds())
            .unwrap();
        video.push((b.pts().unwrap().nseconds(), tai));
    }
    assert!(
        video_sink.is_eos(),
        "the export ended without end of stream: {:?}",
        bus.pop_filtered(&[gst::MessageType::Error])
    );
    let (audio, peak) = audio_reader.join().unwrap();
    pipeline.set_state(gst::State::Null).unwrap();
    bus.disconnect(handler);
    Export { video, audio, peak }
}

/// Without a transition the join is the player's own: each clip's samples are
/// those it has when exported alone. It passed before transitions too; it
/// guards that they change nothing unasked.
#[test]
fn clips_without_a_transition_sound_as_each_does_alone() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let root = root.path();
    let joined = run(root, &format!("[{{{A}}}, {{{B}}}]"));
    let a = run(root, &format!("[{{{A}}}]"));
    let b = run(root, &format!("[{{{B}}}]"));
    assert_eq!(joined.audio.len(), 96_000);
    // Past the first decoded frames of each clip (their overlap with the
    // segment before is there only when its bytes were at hand) and the
    // join's fade.
    assert_eq!(&joined.audio[4_800..48_000], &a.audio[4_800..]);
    assert_eq!(&joined.audio[52_800..], &b.audio[4_800..]);
}

/// A 200 ms transition of each type between two sources: the level of each
/// clip early, in the middle and late, and the pictures and the length as
/// without one.
#[test]
fn each_type_of_transition_between_two_sources_has_its_levels() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let root = root.path();
    let plain = run(root, &format!("[{{{A}}}, {{{B}}}]"));
    assert_eq!(plain.video.len(), 50);
    // (ms of output, gain of the outgoing clip, of the incoming one)
    type Levels = [(usize, f64, f64); 3];
    #[rustfmt::skip]
    let types: [(&str, Levels); 5] = [
        ("mix",      [(920, 0.988, 0.156), (1000, 0.707, 0.707), (1080, 0.156, 0.988)]),
        ("fade_in",  [(920, 0.0, 0.1),     (1000, 0.0, 0.5),     (1080, 0.0, 0.9)]),
        ("fade_out", [(920, 0.9, 0.0),     (1000, 0.5, 0.0),     (1080, 0.1, 0.0)]),
        ("v_fade",   [(920, 0.8, 0.0),     (1000, 0.0, 0.0),     (1080, 0.0, 0.8)]),
        ("cut",      [(920, 1.0, 0.0),     (980, 1.0, 0.0),      (1040, 0.0, 1.0)]),
    ];
    for (kind, levels) in types {
        let out = run(
            root,
            &format!(
                r#"[{{{A}}}, {{{B}, "transition": {{"type": "{kind}", "duration_ms": 200}}}}]"#
            ),
        );
        assert_eq!(out.video, plain.video, "{kind}: the pictures changed");
        assert_eq!(out.audio.len(), plain.audio.len(), "{kind}: the length");
        let (a, b) = (out.tone(500, HZ_A), out.tone(1500, HZ_B));
        assert!(a > 0.3 && b > 0.3, "{kind}: tones {a} and {b}");
        for (ms, old, new) in levels {
            out.assert_gain(ms, HZ_A, a, old, kind);
            out.assert_gain(ms, HZ_B, b, new, kind);
        }
    }
}

/// Each side of a mix keeps its own `audio_tracks`: here one side has none.
#[test]
fn each_clip_keeps_its_audio_tracks_during_a_mix() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let root = root.path();
    let mix = r#""transition": {"type": "mix", "duration_ms": 200}"#;
    let silent_in = run(
        root,
        &format!(r#"[{{{A}}}, {{{B}, "audio_tracks": [], {mix}}}]"#),
    );
    let a = silent_in.tone(500, HZ_A);
    silent_in.assert_gain(1000, HZ_A, a, 0.707, "outgoing keeps its track");
    silent_in.assert_gain(1000, HZ_B, a, 0.0, "incoming has none");
    let silent_out = run(
        root,
        &format!(r#"[{{{A}, "audio_tracks": []}}, {{{B}, {mix}}}]"#),
    );
    let b = silent_out.tone(1500, HZ_B);
    silent_out.assert_gain(1000, HZ_A, b, 0.0, "outgoing has none");
    silent_out.assert_gain(1000, HZ_B, b, 0.707, "incoming keeps its track");
}

/// The outgoing clip has 50 ms of recording past its out point: the mix ends
/// there, with no click. The clip is 920 ms of output, so the mix is
/// [820, 970) ms and not [820, 1020).
#[test]
fn a_mix_is_shortened_to_the_recording_past_the_out_point() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let out = run(
        root.path(),
        r#"[{"in": "1800000003:30000000", "out": "1800000003:950000000"},
            {"in": "1800000001:0", "out": "1800000002:0", "source": "b",
             "transition": {"type": "mix", "duration_ms": 200}}]"#,
    );
    assert_eq!(out.audio.len(), 92_160);
    let (a, b) = (out.tone(500, HZ_A), out.tone(1500, HZ_B));
    out.assert_gain(920, HZ_A, a, 0.5, "shortened");
    out.assert_gain(920, HZ_B, b, 0.866, "shortened");
    out.assert_gain(990, HZ_A, a, 0.0, "after the shortened mix");
    out.assert_gain(990, HZ_B, b, 1.0, "after the shortened mix");
    let step = out.largest_step(800, 1050);
    assert!(step < 0.15, "a step of {step}");
}

/// A 1x clip mixed into a 0.5x one fades over the whole 200 ms of output,
/// past its out point; the slow clip stays silent.
#[test]
fn a_mix_into_slow_motion_fades_the_other_clip_over_its_duration() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let out = run(
        root.path(),
        &format!(
            r#"[{{{A}}},
                {{"in": "1800000002:0", "out": "1800000002:500000000", "source": "b",
                  "speed": 0.5, "transition": {{"type": "mix", "duration_ms": 200}}}}]"#
        ),
    );
    assert_eq!(out.video.len(), 50);
    let a = out.tone(500, HZ_A);
    out.assert_gain(920, HZ_A, a, 0.988, "early");
    out.assert_gain(1000, HZ_A, a, 0.707, "at the boundary");
    out.assert_gain(1080, HZ_A, a, 0.156, "late");
    out.assert_gain(1150, HZ_A, a, 0.0, "after");
    for ms in [1000, 1080, 1500] {
        out.assert_gain(ms, HZ_B, a, 0.0, "slow motion");
    }
}

/// A clip of 200 ms between two 1 s mixes: the second mix waits for the
/// first, [500, 1500) ms, and is [1500, 1700) instead of [700, 1700).
#[test]
fn a_short_clip_gives_no_overlapping_transitions() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let mix = r#""transition": {"type": "mix", "duration_ms": 1000}"#;
    let out = run(
        root.path(),
        &format!(
            r#"[{{{A}}},
                {{"in": "1800000001:0", "out": "1800000001:200000000", "source": "b", {mix}}},
                {{"in": "1800000002:0", "out": "1800000003:0", "source": "c", {mix}}}]"#
        ),
    );
    assert_eq!(out.video.len(), 55);
    let (a, c) = (out.tone(250, HZ_A), out.tone(1950, HZ_C));
    out.assert_gain(1300, HZ_A, a, 0.309, "first mix");
    out.assert_gain(1300, HZ_B, a, 0.951, "first mix");
    out.assert_gain(1300, HZ_C, c, 0.0, "second mix waits");
    out.assert_gain(1800, HZ_B, a, 0.0, "after both");
    out.assert_gain(1800, HZ_C, c, 1.0, "after both");
}

/// A fade-in on the first clip starts from silence, a fade-out on the last
/// ends in it, and a fade-out on a clip with another after it is not heard.
#[test]
fn the_first_clip_fades_in_and_the_last_fades_out() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let out = run(
        root.path(),
        &format!(
            r#"[{{{A}, "fade_in_ms": 500, "fade_out_ms": 500}}, {{{B}, "fade_out_ms": 500}}]"#
        ),
    );
    let (a, b) = (out.tone(750, HZ_A), out.tone(1250, HZ_B));
    assert_eq!(out.audio[0], 0.0, "not silent at the in point");
    assert_eq!(out.audio[95_999], 0.0, "not silent at the out point");
    out.assert_gain(10, HZ_A, a, 0.02, "start of the fade-in");
    out.assert_gain(250, HZ_A, a, 0.5, "middle of the fade-in");
    out.assert_gain(600, HZ_A, a, 1.0, "after the fade-in");
    out.assert_gain(980, HZ_A, a, 1.0, "no fade-out before another clip");
    out.assert_gain(1750, HZ_B, b, 0.5, "middle of the fade-out");
    out.assert_gain(1990, HZ_B, b, 0.02, "end of the fade-out");
}

/// A fade-in that covers the whole of a single clip still leaves the 5 ms
/// fade-out: the export ends in silence.
#[test]
fn a_fade_in_over_the_whole_clip_still_ends_in_silence() {
    let Some(root) = sources(0.5) else {
        return;
    };
    let out = run(
        root.path(),
        r#"[{"in": "1800000001:0", "out": "1800000001:200000000",
             "fade_in_ms": 500, "fade_out_ms": 500}]"#,
    );
    assert_eq!(out.audio.len(), 9_600);
    let peak =
        |range: std::ops::Range<usize>| out.audio[range].iter().fold(0.0f32, |m, x| m.max(x.abs()));
    let (before, last) = (peak(6_000..7_000), peak(9_552..9_600));
    assert!(before > 0.2, "not heard before the fade-out: {before}");
    assert!(last < 0.2, "still {last} in the last 1 ms");
    assert_eq!(out.audio[9_599], 0.0, "not silent at the out point");
}

#[test]
fn a_mix_of_two_full_scale_sources_stays_within_full_scale() {
    let Some(root) = sources(1.0) else {
        return;
    };
    let out = run(
        root.path(),
        &format!(r#"[{{{A}}}, {{{B}, "transition": {{"type": "mix", "duration_ms": 1000}}}}]"#),
    );
    assert!(out.tone(250, HZ_A) > 0.9, "the source is not full scale");
    assert!(out.peak <= 1.0, "peak {}", out.peak);
    // Both are in the middle of the mix.
    assert!(out.tone(1000, HZ_A) > 0.3 && out.tone(1000, HZ_B) > 0.3);
}

/// Values outside the limits and unknown fields refuse the flow when it is
/// built, before anything runs, with an error that names them.
#[test]
fn a_transition_or_fade_outside_the_limits_is_refused() {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    write_segments_as(root.path(), "a", "smpte", false);
    let item = |extra: &str| format!("[{{{A}}}, {{{A}, {extra}}}]");
    for (extra, what) in [
        (
            r#""transition": {"type": "mix", "duration_ms": 2001}"#,
            "duration_ms 2001",
        ),
        (
            r#""transition": {"type": "mix", "duration_ms": -1}"#,
            "duration_ms -1",
        ),
        (
            r#""transition": {"type": "cut", "offset_ms": 2001}"#,
            "offset_ms 2001",
        ),
        (
            r#""transition": {"type": "cut", "offset_ms": -2001}"#,
            "offset_ms -2001",
        ),
        (r#""fade_in_ms": 2001"#, "fade_in_ms 2001"),
        (r#""fade_out_ms": -1"#, "fade_out_ms -1"),
        (r#""transition": {"type": "wipe"}"#, "wipe"),
        (r#""transition": {"type": "mix", "length": 1}"#, "length"),
    ] {
        let err = build_export(root.path(), "limits", "a", &item(extra))
            .err()
            .unwrap_or_else(|| panic!("{} was accepted", extra))
            .to_string();
        assert!(err.contains(what), "{}: {}", extra, err);
    }
    let edge = item(
        r#""transition": {"type": "v_fade", "duration_ms": 2000, "offset_ms": -2000,
           "alignment": "end", "curve": "linear"}, "fade_in_ms": 0, "fade_out_ms": 2000"#,
    );
    assert!(build_export(root.path(), "limits_ok", "a", &edge).is_ok());
}
