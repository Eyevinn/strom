//! A video transition in a running player (#1767): a real pipeline on its
//! clock, `cue`, `cue_next`, `play`.

use super::*;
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
    /// Late ticks and misses, for a failure's message.
    late: u64,
    /// The clips' starts and ends, each with the time it names.
    events: Vec<(ReplayCause, ReplayEventKind)>,
    /// With sound: each audio buffer of [`AUDIO_SPAN`] as (running time from
    /// `play`, samples).
    audio: Vec<(u64, Vec<f32>)>,
}

/// Cue a clip of the source `black` under `root`, queue one of `white` behind
/// it with `video_transition`, and play both out. `sound`: with `audio_out`.
fn run(root: &std::path::Path, video_transition: Option<serde_json::Value>, sound: bool) -> Run {
    let flow_id = Uuid::new_v4();
    let props = props(&[
        ("_media_path", st(root.to_str().unwrap())),
        ("_flow_id", st(&flow_id.to_string())),
        (SOURCE_PROPERTY, st("black")),
        (GROUP_PROPERTY, st("g")),
        (AUDIO_PROPERTY, PropertyValue::Bool(sound)),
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
    // (TAI of the frame shown, luma of the top left pixel)
    let pull = || {
        sink.try_pull_sample(gst::ClockTime::from_seconds(10))
            .map(|s| {
                let tai = s
                    .buffer()
                    .unwrap()
                    .iter_meta::<gst::ReferenceTimestampMeta>()
                    .find(|m| m.reference().can_intersect(&tai_caps))
                    .map(|m| m.timestamp().nseconds())
                    .unwrap();
                let info = gstreamer_video::VideoInfo::from_caps(s.caps().unwrap()).unwrap();
                let frame = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(
                    s.buffer().unwrap(),
                    &info,
                )
                .unwrap();
                (tai, frame.plane_data(0).unwrap()[0])
            })
    };
    let t0 = std::time::Instant::now();
    while pull().is_none_or(|(_, y)| y > 40) {
        assert!(t0.elapsed().as_secs() < 20, "no black picture");
    }
    let cmd = |v: serde_json::Value| {
        tl.apply(timeline::parse_command(v).unwrap()).unwrap();
    };
    let t = |ms: u64| (BASE + ms * MS).to_string();
    cmd(serde_json::json!({"cmd": "cue", "in": {"t": t(500)}, "out": {"t": t(1500)}}));
    let mut next = serde_json::json!({"cmd": "cue_next", "in": {"t": t(2000)},
        "out": {"t": t(3000)}, "source": "white"});
    if let Some(spec) = video_transition {
        next["video_transition"] = spec;
    }
    cmd(next);
    std::thread::sleep(std::time::Duration::from_millis(500));
    // On a tick, as the test of queued clips does (#1443).
    let play_rt = timeline::tick_rt(tl.now_rt() / FRAME as i64 + 10, 25, 1);
    tl.apply_at(
        timeline::parse_command(serde_json::json!({"cmd": "play"}))
            .unwrap()
            .command,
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
        .filter(|(tai, _)| *tai == BASE + 2960 * MS)
        .count()
        < 10
    {
        assert!(t0.elapsed().as_secs() < 20, "the queue did not play out");
        frames.push(pull().expect("no picture"));
    }
    let first = frames
        .iter()
        .position(|(tai, _)| *tai == BASE + 520 * MS)
        .expect("clip a not shown")
        - 1;
    let shown: Vec<(u64, u8)> = frames[first..].iter().take(50).copied().collect();
    let late: u64 = tl
        .diagnostics()
        .angles
        .iter()
        .map(|a| a.late_ticks + a.misses)
        .sum();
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
        late,
        events: seen,
        audio,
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
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_video_transition_leaves_frame_audio_and_event_times_as_a_cut_has_them() {
    gst::init().unwrap();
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
    let plain = run(root.path(), None, true);
    let mixed = run(root.path(), Some(mix()), true);
    let late = format!("{} and {} late ticks or misses", plain.late, mixed.late);
    // The one difference there is to be: the pictures.
    assert_cut(&plain);
    assert!(
        mixed.shown.iter().any(|(_, y)| (26..=226).contains(y)),
        "no transition: {:?}",
        mixed.shown
    );
    assert_eq!(times(&plain), cut_times(), "{late}");
    assert_eq!(times(&mixed), times(&plain), "{late}");
    assert_eq!(mixed.events, plain.events);
    assert_eq!(plain.events.len(), 3, "{:?}", plain.events);
    // The same buffers at the same times, with the same sound in them.
    let layout =
        |r: &Run| -> Vec<(u64, usize)> { r.audio.iter().map(|(at, s)| (*at, s.len())).collect() };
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
}
