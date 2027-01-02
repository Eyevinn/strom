//! A video transition in a running player (#1767): a real pipeline on its
//! clock, `cue`, `cue_next`, `play`.

use super::live_load::{log_players, take_mix_lines};
use super::video_transitions::{off_the_mix, play};
use super::*;
use crate::blocks::builtin::mediaplayer::replay::player::slow_release;
use strom_types::replay::{ReplayCause, ReplayEventKind};

const BASE: u64 = 1_800_000_000_000_000_000;
const MS: u64 = 1_000_000;
const FRAME: u64 = 40 * MS;
/// The audio compared: from the tick of `play`, past the end of both clips.
const AUDIO_SPAN: u64 = 2200 * MS;

/// What a run of the two clips put out.
struct Run {
    /// The 50 frames of the two clips: (TAI of the frame shown, luma of the
    /// top left pixel).
    shown: Vec<(u64, u8)>,
    /// The bytes of those frames.
    pictures: Vec<Vec<u8>>,
    /// Late ticks and misses in the play window: from just before `play` is
    /// applied until the frames are read.
    late: u64,
    /// The clips' starts and ends, each with the time it names.
    events: Vec<(ReplayCause, ReplayEventKind)>,
    /// With sound: each audio buffer of [`AUDIO_SPAN`] as (running time from
    /// `play`, samples).
    audio: Vec<(u64, Vec<f32>)>,
    /// `transitions_given_up` of the player at the end.
    given_up: u64,
}

/// Commands a run sends beside those of its clips.
#[derive(Default)]
struct Extra {
    /// Before the clips are cued.
    before_cue: Vec<serde_json::Value>,
    /// Before `play`, once the clips are queued.
    before_play: Vec<serde_json::Value>,
    /// Each once the frame with this TAI has been read.
    during: Vec<(u64, serde_json::Value)>,
}

/// Two clips of 25 output frames each to play out: the source cued first, the
/// commands, and what tells where the 50 frames are in the output.
struct Clips {
    source: &'static str,
    cue: serde_json::Value,
    next: serde_json::Value,
    play: serde_json::Value,
    /// The first frame whose TAI is not that of frame 0, and its TAI.
    second: (usize, u64),
    /// The TAI of the last frame, which stays.
    last: u64,
    /// The player's `layout_changes`.
    layout_changes: bool,
    extra: Extra,
}

fn at(ms: u64) -> String {
    (BASE + ms * MS).to_string()
}

/// Cue a clip of the source `black` under `root`, queue one of `white` behind
/// it with `video_transition`, and play both out. `sound`: with `audio_out`.
fn run(root: &std::path::Path, video_transition: Option<serde_json::Value>, sound: bool) -> Run {
    let mut next = serde_json::json!({"cmd": "cue_next", "in": {"t": at(2000)},
        "out": {"t": at(3000)}, "source": "white"});
    if let Some(spec) = video_transition {
        next["video_transition"] = spec;
    }
    let clips = Clips {
        source: "black",
        cue: serde_json::json!({"cmd": "cue", "in": {"t": at(500)}, "out": {"t": at(1500)}}),
        next,
        play: serde_json::json!({"cmd": "play"}),
        second: (1, BASE + 520 * MS),
        last: BASE + 2960 * MS,
        layout_changes: false,
        extra: Extra::default(),
    };
    run_clips(root, clips, sound)
}

/// Play `clips` out in a running player of the sources under `root`.
fn run_clips(root: &std::path::Path, clips: Clips, sound: bool) -> Run {
    let flow_id = Uuid::new_v4();
    let props = props(&[
        ("_media_path", st(root.to_str().unwrap())),
        ("_flow_id", st(&flow_id.to_string())),
        (SOURCE_PROPERTY, st(clips.source)),
        (GROUP_PROPERTY, st("g")),
        (AUDIO_PROPERTY, PropertyValue::Bool(sound)),
        (
            LAYOUT_CHANGES_PROPERTY,
            PropertyValue::Bool(clips.layout_changes),
        ),
    ]);
    let built = build("mix_test", &props, SessionThreadConfig::new()).unwrap();
    let pipeline = gst::Pipeline::new();
    crate::gst::thread_priority::reset_streaming_threads(&pipeline);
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
    let sink = gst_app::AppSink::builder()
        .caps(&gst::Caps::builder("video/x-raw").build())
        .sync(false)
        .build();
    pipeline.add(&sink).unwrap();
    elements["mix_test:video_out"].link(&sink).unwrap();
    let asink = sound.then(|| {
        let asink = gst_app::AppSink::builder().sync(false).build();
        pipeline.add(&asink).unwrap();
        elements["mix_test:audio_out"].link(&asink).unwrap();
        asink
    });
    let bus = pipeline.bus().unwrap();
    let handler = (built.bus_message_handler.unwrap())(
        &bus,
        flow_id,
        crate::events::EventBroadcaster::default(),
    );
    pipeline.set_state(gst::State::Playing).unwrap();
    let tl = timeline::get(flow_id, "g").unwrap();
    let mut events = tl.subscribe();
    let tai_caps = gst::Caps::builder("timestamp/x-tai").build();
    // (TAI of the frame shown, its bytes)
    let pull = || {
        sink.try_pull_sample(gst::ClockTime::from_seconds(10))
            .map(|s| {
                let buffer = s.buffer().unwrap();
                let tai = buffer
                    .iter_meta::<gst::ReferenceTimestampMeta>()
                    .find(|m| m.reference().can_intersect(&tai_caps))
                    .map(|m| m.timestamp().nseconds())
                    .unwrap();
                let data = buffer.map_readable().unwrap().to_vec();
                (tai, data)
            })
    };
    let t0 = std::time::Instant::now();
    while pull().is_none_or(|(_, data)| data[0] > 40) {
        assert!(t0.elapsed().as_secs() < 20, "no black picture");
    }
    let cmd = |v: serde_json::Value| {
        tl.apply(timeline::parse_command(v).unwrap()).unwrap();
    };
    let mut extra = clips.extra;
    for c in extra.before_cue {
        cmd(c);
    }
    cmd(clips.cue);
    cmd(clips.next);
    std::thread::sleep(std::time::Duration::from_millis(500));
    for c in extra.before_play {
        cmd(c);
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // On a tick, as the test of queued clips does (#1443).
    let play_rt = timeline::tick_rt(tl.now_rt() / FRAME as i64 + 10, 25, 1);
    // Late ticks and misses of the player so far.
    let behind = || -> u64 {
        tl.diagnostics()
            .angles
            .iter()
            .map(|a| a.late_ticks + a.misses)
            .sum()
    };
    let behind_before = behind();
    tl.apply_at(
        timeline::parse_command(clips.play).unwrap().command,
        play_rt,
    )
    .unwrap();
    assert!(tl.now_rt() < play_rt, "the phase is not fixed");
    let mut frames = Vec::new();
    let t0 = std::time::Instant::now();
    while frames
        .iter()
        .rev()
        .take(10)
        .filter(|(tai, _)| *tai == clips.last)
        .count()
        < 10
    {
        assert!(t0.elapsed().as_secs() < 20, "the queue did not play out");
        let frame = pull().expect("no picture");
        extra.during.retain(|(tai, c)| {
            let due = *tai == frame.0;
            if due {
                cmd(c.clone());
            }
            !due
        });
        frames.push(frame);
    }
    let late = behind() - behind_before;
    let first = frames
        .iter()
        .position(|(tai, _)| *tai == clips.second.1)
        .and_then(|at| at.checked_sub(clips.second.0));
    // A player that fell behind may have skipped these frames: the caller
    // then gets no frames, and the count that says why.
    assert!(first.is_some() || late > 0, "clip a not shown");
    let (shown, pictures): (Vec<(u64, u8)>, Vec<Vec<u8>>) = frames
        .into_iter()
        .skip(first.unwrap_or(usize::MAX))
        .take(50)
        .map(|(tai, data)| ((tai, data[0]), data))
        .unzip();
    let mut audio = Vec::new();
    if let Some(asink) = &asink {
        // Running time from 0, on the clock the ticks are on.
        let play = play_rt as u64;
        loop {
            let s = asink
                .try_pull_sample(gst::ClockTime::from_seconds(10))
                .expect("no audio");
            let b = s.buffer().unwrap();
            let pts = b.pts().unwrap().nseconds();
            if pts >= play + AUDIO_SPAN {
                break;
            }
            if pts >= play {
                let map = b.map_readable().unwrap();
                let samples: Vec<f32> = map
                    .as_slice()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| f32::from_le_bytes(*c))
                    .collect();
                audio.push((pts - play, samples));
            }
        }
    }
    let given_up: u64 = tl
        .diagnostics()
        .angles
        .iter()
        .map(|a| a.transitions_given_up)
        .sum();
    assert!(
        extra.during.is_empty() || late > 0,
        "a command was not sent"
    );
    let mut seen = Vec::new();
    while let Ok(ev) = events.try_recv() {
        if matches!(
            ev.kind,
            ReplayEventKind::ItemStarted { .. } | ReplayEventKind::Ended { .. }
        ) {
            seen.push((ev.cause, ev.kind));
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
    bus.disconnect(handler);
    Run {
        shown,
        pictures,
        late,
        events: seen,
        audio,
        given_up,
    }
}

/// The frame times of the two clips played with a cut between them.
fn cut_times() -> Vec<u64> {
    (0..25)
        .map(|k| BASE + 480 * MS + k * FRAME)
        .chain((0..25).map(|k| BASE + 2000 * MS + k * FRAME))
        .collect()
}

fn times(run: &Run) -> Vec<u64> {
    run.shown.iter().map(|(tai, _)| *tai).collect()
}

/// Black up to the boundary and white from it on: no blended frame.
fn assert_cut(run: &Run) {
    let luma: Vec<u8> = run.shown.iter().map(|(_, y)| *y).collect();
    assert!(luma[..25].iter().all(|y| *y <= 20), "before: {luma:?}");
    assert!(luma[25..].iter().all(|y| *y >= 230), "after: {luma:?}");
}

fn mix() -> serde_json::Value {
    serde_json::json!({"type": "mix", "duration_ms": 400})
}

/// The two video sources, without sound.
fn pictures() -> tempfile::TempDir {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    write_segments_as(root.path(), "black", "black", true);
    write_segments_as(root.path(), "white", "white", true);
    root
}

#[test]
#[serial_test::serial(replay_real_time)]
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_running_player_mixes_into_a_queued_clip() {
    let root = pictures();
    let run = run(root.path(), Some(mix()), false);
    // The timing is that of a cut.
    assert_eq!(
        times(&run),
        cut_times(),
        "{} late ticks or misses",
        run.late
    );
    // Ten frames of 400 ms, five each side of the boundary, between black and
    // white, rising.
    let luma: Vec<u8> = run.shown.iter().map(|(_, y)| *y).collect();
    assert!(luma[..20].iter().all(|y| *y <= 20), "before: {luma:?}");
    assert!(
        luma[20..30].iter().all(|y| (26..=226).contains(y)),
        "during: {luma:?}"
    );
    assert!(
        luma[20..30].windows(2).all(|w| w[1] > w[0]),
        "rising: {luma:?}"
    );
    assert!(luma[30..].iter().all(|y| *y >= 230), "after: {luma:?}");
    // Both clips ended, the second held at its out, as with a cut.
    let started = run
        .events
        .iter()
        .filter(|e| matches!(e.1, ReplayEventKind::ItemStarted { .. }))
        .count();
    assert_eq!((started, run.events.len() - started), (1, 2));
}

#[test]
#[serial_test::serial(replay_real_time)]
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_cut_with_a_duration_stays_a_cut_in_a_running_player() {
    let root = pictures();
    let run = run(
        root.path(),
        Some(serde_json::json!({"type": "cut", "duration_ms": 400})),
        false,
    );
    assert_eq!(
        times(&run),
        cut_times(),
        "{} late ticks or misses",
        run.late
    );
    assert_cut(&run);
}

#[test]
#[serial_test::serial(replay_real_time)]
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_video_transition_leaves_frame_audio_and_event_times_as_a_cut_has_them() {
    gst::init().unwrap();
    // What the player says of the transition, for a failure's message (#1936).
    log_players();
    let root = tempfile::tempdir().unwrap();
    // A tone each, so that audio mixed or moved at the boundary is seen.
    for (name, hz) in [("black", 440), ("white", 880)] {
        let size = (320, 240);
        let written =
            write_av_segments_pattern(root.path(), name, hz, size, (25, 1), &[], 0.5, name);
        if written.is_none() {
            skip_for_missing_elements("the AAC elements");
            return;
        }
    }
    // Both runs make one attempt, so they are always compared as a pair. An
    // attempt in which either fell behind is run again, three at most (#1855).
    rerun_while_behind("video transition", 3, || {
        let plain = run(root.path(), None, true);
        // Only the lines of the mixed run are wanted.
        take_mix_lines();
        let mixed = run(root.path(), Some(mix()), true);
        let log = take_mix_lines().map_or_else(|| "no player log".into(), |l| l.join("\n"));
        let late = format!("{} and {} late ticks or misses", plain.late, mixed.late);
        if plain.late > 0 || mixed.late > 0 {
            return Err(format!("{late} in the play window (plain and mixed run)"));
        }
        // The one difference there is to be: the pictures.
        assert_cut(&plain);
        assert!(
            mixed.shown.iter().any(|(_, y)| (26..=226).contains(y)),
            "no transition: {:?}\n{log}",
            mixed.shown
        );
        // On every run that passes: the lines a failure needs are collected.
        for want in [
            "pictures for the transition into queued clip 1 are in",
            "transition into queued clip 1 planned",
        ] {
            assert!(log.contains(want), "no `{want}` in the player log:\n{log}");
        }
        assert_eq!(times(&plain), cut_times(), "{late}");
        assert_eq!(times(&mixed), times(&plain), "{late}");
        assert_eq!(mixed.events, plain.events);
        assert_eq!(plain.events.len(), 3, "{:?}", plain.events);
        // The same buffers at the same times, with the same sound in them.
        let layout = |r: &Run| -> Vec<(u64, usize)> {
            r.audio.iter().map(|(at, s)| (*at, s.len())).collect()
        };
        assert_eq!(layout(&mixed), layout(&plain), "{late}");
        let count: usize = plain.audio.iter().map(|(_, s)| s.len()).sum();
        // 2.2 s of stereo at 48 kHz.
        assert_eq!(count, 211_200, "{late}");
        for ((at, a), (_, b)) in plain.audio.iter().zip(&mixed.audio) {
            let apart = a
                .iter()
                .zip(b)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(apart < 0.01, "audio {apart} apart at {at} ns; {late}");
        }
        // Sound in both clips, not silence equal to silence.
        for at in [500 * MS, 1500 * MS] {
            let heard = plain
                .audio
                .iter()
                .filter(|(t, _)| (at..at + 2 * FRAME).contains(t))
                .any(|(_, s)| s.iter().any(|x| x.abs() > 0.2));
            assert!(heard, "silent at {at} ns; {late}");
        }
        Ok(())
    });
}

/// A 400 ms mix between a 1x and a 0.5x clip, in both orders, of moving
/// B-frame pictures. Every frame a running player puts out is the one an
/// export of the same clip list puts out, and every mixed one is the mix of
/// the frames the two clips show there by themselves: each its own, at its own
/// speed.
#[test]
#[serial_test::serial(replay_real_time)]
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_running_player_mixes_the_frames_an_export_mixes() {
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write_segments_with(root, "a", "ball", true, 2);
    let flipped = "ball ! videoflip method=rotate-180";
    write_segments_with(root, "b", flipped, true, 2);
    let export = |clips: String| play(root, &clips, None, false).frames;
    let item = |source: &str, from: u64, to: u64, speed: f64, extra: &str| {
        format!(
            r#"{{"in": "{}", "out": "{}", "source": "{source}", "speed": {speed}{extra}}}"#,
            at(from),
            at(to)
        )
    };
    // The speed and Out of "a" (In 1 s), the same for "b" (In 2 s), then: the
    // Out of "a" for it to reach the end of the window by itself, and the In
    // of "b" 5 output frames earlier.
    for (a_speed, a_out, b_speed, b_out, a_longer, b_earlier) in [
        (1.0, 2000, 0.5, 2500, 2200, 1900),
        (0.5, 1500, 1.0, 3000, 1600, 1800),
    ] {
        let order = format!("{a_speed}x into {b_speed}x");
        let extra = r#", "video_transition": {"type": "mix", "duration_ms": 400}"#;
        let offline = export(format!(
            "[{}, {}]",
            item("a", 1000, a_out, a_speed, ""),
            item("b", 2000, b_out, b_speed, extra)
        ));
        assert_eq!(offline.len(), 50, "{order}");
        let a = export(format!("[{}]", item("a", 1000, a_longer, a_speed, "")));
        let b = export(format!("[{}]", item("b", b_earlier, b_out, b_speed, "")));
        let second = offline
            .iter()
            .position(|f| f.tai != offline[0].tai)
            .unwrap();
        let live = run_clips(
            root,
            Clips {
                source: "a",
                cue: serde_json::json!({"cmd": "cue", "in": {"t": at(1000)},
                    "out": {"t": at(a_out)}}),
                next: serde_json::json!({"cmd": "cue_next", "in": {"t": at(2000)},
                    "out": {"t": at(b_out)}, "source": "b", "speed": b_speed,
                    "video_transition": {"type": "mix", "duration_ms": 400}}),
                play: serde_json::json!({"cmd": "play", "speed": a_speed}),
                second: (second, offline[second].tai),
                last: offline[49].tai,
                layout_changes: false,
                extra: Extra::default(),
            },
            false,
        );
        let late = format!("{order}, {} late ticks or misses", live.late);
        let exported: Vec<u64> = offline.iter().map(|f| f.tai).collect();
        assert_eq!(times(&live), exported, "{late}");
        assert_eq!(live.pictures.len(), 50, "{late}");
        for (k, (got, want)) in live.pictures.iter().zip(&offline).enumerate() {
            assert!(*got == want.data, "frame {k} is not the export's: {late}");
        }
        for k in 20..30 {
            // A clip shows each source frame for 1 / speed output frames:
            // that far back is another picture, so a wrong one shows.
            let j = k - 20;
            let back = |speed: f64| (1.0 / speed) as usize;
            assert!(a[k].data != a[k - back(a_speed)].data, "a holds at {k}");
            let moved = b[j + back(b_speed)].data != b[j].data;
            assert!(moved, "b holds at {j}");
            let t = (k - 19) as f32 / 11.0;
            let off = off_the_mix(&live.pictures[k], &a[k].data, &b[j].data, t);
            assert!(off <= 1, "frame {k} is off the mix by {off}: {late}");
        }
    }
}

/// A line for each frame of `got` that is not the export's, saying what it is
/// instead: `cut` is what the same player put out with no video transition,
/// which tells a frame that was not mixed from one mixed otherwise (#1871).
fn off_the_export(got: &[Vec<u8>], cut: &[Vec<u8>], export: &[&[u8]]) -> Vec<String> {
    let mut lines = Vec::new();
    for (k, (got, want)) in got.iter().zip(export).enumerate() {
        if got.as_slice() == *want {
            continue;
        }
        let mut is = Vec::new();
        if cut.get(k) == Some(got) {
            is.push("the cut's frame".to_string());
        }
        for (j, other) in export.iter().enumerate() {
            if got.as_slice() == *other {
                is.push(format!("the export's frame {j}"));
            }
        }
        if is.is_empty() && got.len() == want.len() {
            let apart = got.iter().zip(*want).map(|(a, b)| a.abs_diff(*b));
            let (bytes, most) = apart
                .filter(|d| *d > 0)
                .fold((0usize, 0u8), |(n, most), d| (n + 1, most.max(d)));
            is.push(format!(
                "neither: {bytes} of {} bytes differ, by up to {most}",
                got.len()
            ));
        } else if is.is_empty() {
            is.push(format!("{} bytes, the export's {}", got.len(), want.len()));
        }
        lines.push(format!("frame {k} is not the export's: {}", is.join(", ")));
    }
    lines
}

/// A 400 ms mix from a 320x240 clip into a 640x480 one (`layout_changes` on),
/// of moving B-frame pictures, in a running player: every frame is the one an
/// export of the same clip list puts out, the size changes once, on the first
/// frame after the transition, and the frame times and events are those of a
/// cut. Fails without the fit: the picture cuts on frame 25.
#[test]
#[serial_test::serial(replay_real_time)]
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_running_player_mixes_two_picture_sizes_as_an_export_does() {
    use std::io::Write as _;
    gst::init().unwrap();
    // When the transition's pictures came and what was planned (#1871).
    log_players();
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write_segments_with(root, "a", "ball", true, 2);
    let flipped = "ball ! videoflip method=rotate-180";
    write_segments_sized(root, "b", flipped, true, 2, BASE as i64, (640, 480));
    let clips = format!(
        r#"[{{"in": "{}", "out": "{}", "source": "a"}},
            {{"in": "{}", "out": "{}", "source": "b",
              "video_transition": {{"type": "mix", "duration_ms": 400}}}}]"#,
        at(1000),
        at(2000),
        at(2000),
        at(3000)
    );
    let offline = play(root, &clips, None, true).frames;
    assert_eq!(offline.len(), 50);
    let live = |video_transition: Option<serde_json::Value>| {
        let mut next = serde_json::json!({"cmd": "cue_next", "in": {"t": at(2000)},
            "out": {"t": at(3000)}, "source": "b"});
        if let Some(spec) = video_transition {
            next["video_transition"] = spec;
        }
        let clips = Clips {
            source: "a",
            cue: serde_json::json!({"cmd": "cue", "in": {"t": at(1000)},
                "out": {"t": at(2000)}}),
            next,
            play: serde_json::json!({"cmd": "play"}),
            second: (1, offline[1].tai),
            last: offline[49].tai,
            layout_changes: true,
            extra: Extra::default(),
        };
        run_clips(root, clips, false)
    };
    // The player's lines of each run follow its name.
    let say = |line: &str| writeln!(std::io::stderr(), "two picture sizes: {line}").unwrap();
    say("the run with a cut");
    let plain = live(None);
    say("the run with a mix");
    let mixed = live(Some(mix()));
    let late = format!("{} and {} late ticks or misses", plain.late, mixed.late);
    // Before any assertion, so that the first to fail does not hide the rest.
    let export_data: Vec<&[u8]> = offline.iter().map(|f| f.data.as_slice()).collect();
    for line in off_the_export(&mixed.pictures, &plain.pictures, &export_data) {
        say(&line);
    }
    let exported: Vec<u64> = offline.iter().map(|f| f.tai).collect();
    assert_eq!(times(&mixed), exported, "{late}");
    assert_eq!(times(&mixed), times(&plain), "{late}");
    assert_eq!(mixed.events, plain.events);
    assert_eq!(mixed.pictures.len(), 50, "{late}");
    for (k, (got, want)) in mixed.pictures.iter().zip(&offline).enumerate() {
        let (width, height) = if k < 30 { (320, 240) } else { (640, 480) };
        assert_eq!(
            got.len(),
            width * height * 3 / 2,
            "size of frame {k}: {late}"
        );
        assert!(*got == want.data, "frame {k} is not the export's: {late}");
    }
    let both = mixed.pictures.iter().zip(&plain.pictures);
    for (k, (got, cut)) in both.enumerate().take(30).skip(20) {
        assert!(got != cut, "frame {k} is not mixed: {late}");
    }
}

/// `decoded_budget` of the only angle; `None` goes back to the default.
fn budget(mb: Option<u64>) -> serde_json::Value {
    let mut c = serde_json::json!({"cmd": "decoded_budget"});
    if let Some(mb) = mb {
        c["mb"] = mb.into();
    }
    c
}

/// The two clips of [`run`], played at `speed`, with `extra` commands.
fn run_budget(
    root: &std::path::Path,
    video_transition: Option<serde_json::Value>,
    speed: f64,
    extra: Extra,
) -> Run {
    let mut next = serde_json::json!({"cmd": "cue_next", "in": {"t": at(2000)},
        "out": {"t": at(3000)}, "source": "white"});
    if let Some(spec) = video_transition {
        next["video_transition"] = spec;
    }
    let clips = Clips {
        source: "black",
        cue: serde_json::json!({"cmd": "cue", "in": {"t": at(500)}, "out": {"t": at(1500)}}),
        next,
        play: serde_json::json!({"cmd": "play", "speed": speed}),
        second: (1, BASE + 520 * MS),
        last: BASE + 2960 * MS,
        layout_changes: false,
        extra,
    };
    run_clips(root, clips, false)
}

/// Lowered to the floor when the frame `lower` is read, back at `raise`.
fn lower_and_raise(lower: u64, raise: u64) -> Extra {
    Extra {
        during: vec![(lower, budget(Some(0))), (raise, budget(None))],
        ..Default::default()
    }
}

/// Lowering and raising the decoded budget during play (#2205) at 1x and at
/// 0.2x, and before a play from paused, gives the frames of a run without the
/// commands.
#[test]
#[serial_test::serial(replay_real_time)]
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_budget_change_misses_and_repeats_no_picture() {
    let root = pictures();
    for (speed, lower, raise) in [
        (1.0, cut_times()[10], cut_times()[30]),
        (0.2, BASE + 560 * MS, BASE + 720 * MS),
    ] {
        let without = run_budget(root.path(), None, speed, Extra::default());
        let with = run_budget(root.path(), None, speed, lower_and_raise(lower, raise));
        assert_eq!(times(&with), times(&without), "speed {speed}");
        assert_eq!((without.late, with.late), (0, 0), "speed {speed}");
    }
    let paused = Extra {
        before_play: vec![
            serde_json::json!({"cmd": "pause"}),
            budget(Some(0)),
            budget(None),
        ],
        ..Default::default()
    };
    let run = run_budget(root.path(), None, 1.0, paused);
    assert_eq!(
        times(&run),
        cut_times(),
        "{} late ticks or misses",
        run.late
    );
}

/// A mix that is playing when the budget is lowered, and raised again later
/// in it, finishes as planned.
#[test]
#[serial_test::serial(replay_real_time)]
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_mix_that_is_playing_survives_a_lowered_budget() {
    let root = pictures();
    let without = run_budget(root.path(), Some(mix()), 1.0, Extra::default());
    // Both inside the mix, frames 20 to 30.
    let changed = lower_and_raise(cut_times()[21], cut_times()[27]);
    let with = run_budget(root.path(), Some(mix()), 1.0, changed);
    assert_eq!(
        with.shown, without.shown,
        "{} late ticks or misses",
        with.late
    );
}

/// A mix that does not fit the budget when it is queued is given up, and the
/// frames are those of a cut.
#[test]
#[serial_test::serial(replay_real_time)]
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_mix_that_does_not_fit_a_lowered_budget_keeps_the_timing() {
    let root = pictures();
    let lowered = Extra {
        before_cue: vec![budget(Some(0))],
        ..Default::default()
    };
    let waited = slow_release::waits("mix_test");
    let run = run_budget(root.path(), Some(mix()), 1.0, lowered);
    assert_eq!(
        times(&run),
        cut_times(),
        "{} late ticks or misses",
        run.late
    );
    assert_cut(&run);
    assert!(
        run.given_up > 0 || slow_release::waits("mix_test") > waited,
        "the mix was not held to the budget"
    );
}
