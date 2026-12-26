//! A video transition in a running player (#1767): a real pipeline on its
//! clock, `cue`, `cue_next` with a mix, `play`.

use super::*;
use strom_types::replay::ReplayEventKind;

#[test]
#[cfg_attr(target_os = "macos", ignore = "fails on the macOS CI runner, #1436")]
fn a_running_player_mixes_into_a_queued_clip() {
    const BASE: u64 = 1_800_000_000_000_000_000;
    const MS: u64 = 1_000_000;
    const FRAME: u64 = 40 * MS;
    gst::init().unwrap();
    let root = tempfile::tempdir().unwrap();
    write_segments_as(root.path(), "black", "black", true);
    write_segments_as(root.path(), "white", "white", true);
    let flow_id = Uuid::new_v4();
    let props = props(&[
        ("_media_path", st(root.path().to_str().unwrap())),
        ("_flow_id", st(&flow_id.to_string())),
        (SOURCE_PROPERTY, st("black")),
        (GROUP_PROPERTY, st("g")),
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
    cmd(
        serde_json::json!({"cmd": "cue_next", "in": {"t": t(2000)}, "out": {"t": t(3000)},
        "source": "white", "video_transition": {"type": "mix", "duration_ms": 400}}),
    );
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
    // The timing is that of a cut.
    let want: Vec<u64> = (0..25)
        .map(|k| BASE + 480 * MS + k * FRAME)
        .chain((0..25).map(|k| BASE + 2000 * MS + k * FRAME))
        .collect();
    let got: Vec<u64> = shown.iter().map(|(tai, _)| *tai).collect();
    let late: u64 = tl
        .diagnostics()
        .angles
        .iter()
        .map(|a| a.late_ticks + a.misses)
        .sum();
    assert_eq!(got, want, "{late} late ticks or misses");
    // Ten frames of 400 ms, five each side of the boundary, between black and
    // white, rising.
    let luma: Vec<u8> = shown.iter().map(|(_, y)| *y).collect();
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
    let (mut started, mut ended) = (0, 0);
    while let Ok(ev) = events.try_recv() {
        match ev.kind {
            ReplayEventKind::ItemStarted { .. } => started += 1,
            ReplayEventKind::Ended { .. } => ended += 1,
            _ => {}
        }
    }
    // Both clips ended, the second held at its out, as with a cut.
    assert_eq!((started, ended), (1, 2));
    pipeline.set_state(gst::State::Null).unwrap();
    bus.disconnect(handler);
}
