//! Stinger takes against a real vision mixer, frame by frame.
//!
//! Each clip is built so the program output says which clip frame the mixer
//! used: a classic clip covers only the left half, so the switch beneath
//! shows on the right; a matte clip's edge moves a known step per frame, so
//! the position of the old/new boundary names the matte frame on air. The
//! tests assert the clip lands on consecutive output frames from its first,
//! the cut lands on the cut point's frame, and every matte frame lines up
//! with the program frame it was meant for.

use crate::common;
use crate::stinger as rig;

use gstreamer::prelude::*;
use gstreamer_base::prelude::AggregatorExt;
use rig::*;
use strom_types::stinger::{StingerLayout, StingerVariant};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn gpu_stingers_land_frame_accurately() {
    // Still runs on the Linux CI job, and on the Windows job where it has GL.
    if common::skip_known_ci_failure(
        &["macos"],
        "clip analysis did not finish within 30 s on the macOS runner, #1779",
    ) {
        return;
    }
    if !common::gl_available(GL_ELEMENTS) || !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = start("gpu", "gpu").await;
    let s = r.state.stinger_state(&r.flow_id, &r.mixer()).await.unwrap();
    assert!(s.matte_supported);
    assert_eq!(
        s.clips.iter().map(|c| c.variant).collect::<Vec<_>>(),
        vec![
            Some(StingerVariant::Classic),
            Some(StingerVariant::TrackMatte),
            Some(StingerVariant::MaskOnly)
        ]
    );

    // Red to blue, classic.
    classic_take(&r).await;
    r.wait_until_parked().await;

    // Blue back to red through the side-by-side matte, cueing on the way.
    r.drain().await;
    let take = r
        .state
        .stinger_take(&r.flow_id, &r.mixer(), Some(1), None)
        .await
        .expect("track matte take");
    assert_eq!(take.variant, StingerVariant::TrackMatte);
    let n = r.clip_frames(1).await;
    // Pad state half way through the clip, for a failure message.
    let snapshot = {
        let (state, flow, mixer) = (r.state.clone(), r.flow_id, r.mixer());
        let wait = take.take_to_air_ms as u64 + 500;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            mixer_pads_of(&state, flow, &mixer).await
        })
    };
    let frames = r.collect(take.take_to_air_ms as u64 + 1600).await;
    let pads_mid_take = snapshot.await.unwrap();
    let start = frames
        .iter()
        .find(|(_, f)| colour(px(f, 3, 3)) == Colour::Yellow)
        .map(|(t, _)| *t)
        .expect("the graphic never went on air");
    // Every program frame's edge, so a failure shows the whole take.
    let seen: Vec<String> = frames
        .iter()
        .map(|(t, f)| format!("{}:{}", frame_index(*t, start), edge(f, Colour::Red)))
        .collect();
    // Middle-row pixels of the frame half way through, for a failure message.
    let mid_row = frames
        .iter()
        .find(|(t, _)| frame_index(*t, start) == n as i64 / 2)
        .map(|(_, f)| {
            (0..8)
                .map(|i| format!("{:?}", px(f, i * W / 8, H / 2)))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    for (t, f) in &frames {
        let k = frame_index(*t, start);
        if (0..n as i64).contains(&k) {
            let measured = edge(f, Colour::Red);
            let expected = matte_edge(k as usize);
            assert!(
                measured.abs_diff(expected) <= 3,
                "program frame {k} shows matte edge {measured}, clip frame {k} has {expected}; \
                 frame:edge {seen:?}; middle row half way: {mid_row}; pads mid take:\n{pads_mid_take}\nreport {:?}",
                r.state
                    .stinger_state(&r.flow_id, &r.mixer())
                    .await
                    .unwrap()
                    .last_take
            );
            assert_eq!(
                colour(px(f, 3, 3)),
                Colour::Yellow,
                "frame {k}: graphic on top"
            );
        } else if k < 0 {
            assert_eq!(
                edge(f, Colour::Red),
                0,
                "frame {k}: old source before the clip"
            );
        } else {
            assert_eq!(
                edge(f, Colour::Red),
                W,
                "frame {k}: new source after the clip"
            );
            assert_ne!(
                colour(px(f, 3, 3)),
                Colour::Yellow,
                "frame {k}: graphic gone"
            );
        }
    }
    let report = r.wait_for_report(1).await;
    assert!(report.cue_ms.is_some(), "the take had to cue clip 1");
    assert_eq!(report.frames_arrived, n, "{report:?}");
    r.wait_until_parked().await;

    // Red to blue through the mask only.
    r.drain().await;
    let take = r
        .state
        .stinger_take(&r.flow_id, &r.mixer(), Some(2), None)
        .await
        .expect("mask take");
    assert_eq!(take.variant, StingerVariant::MaskOnly);
    let n = r.clip_frames(2).await;
    let frames = r.collect(take.take_to_air_ms as u64 + 1600).await;
    let edges: Vec<(u64, u32)> = frames
        .iter()
        .map(|(t, f)| (*t, edge(f, Colour::Blue)))
        .collect();
    // Frame 1 is the first with any of the new source.
    let first = edges
        .iter()
        .find(|(_, e)| *e > 0)
        .map(|(t, _)| *t)
        .expect("the mask never moved");
    let start = first - FRAME_NS;
    for (t, e) in &edges {
        let k = frame_index(*t, start);
        let expected = if k < 0 {
            0
        } else if k >= n as i64 {
            W
        } else {
            matte_edge(k as usize)
        };
        assert!(
            e.abs_diff(expected) <= 3,
            "program frame {k} shows edge {e}, expected {expected}; frame:edge {:?}",
            edges
                .iter()
                .map(|(t, e)| format!("{}:{}", frame_index(*t, start), e))
                .collect::<Vec<_>>()
        );
    }
    let report = r.wait_for_report(2).await;
    assert_eq!(report.frames_arrived, n, "{report:?}");

    r.state.stop_flow(&r.flow_id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn cpu_stingers_play_classic() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = start("cpu", "cpu").await;
    let s = r.state.stinger_state(&r.flow_id, &r.mixer()).await.unwrap();
    assert!(!s.matte_supported);
    assert_eq!(s.clips[1].variant, Some(StingerVariant::Classic));
    assert_eq!(s.clips[1].downgraded_from, Some(StingerVariant::TrackMatte));
    assert_eq!(
        s.clips[1].info.as_ref().unwrap().detected_layout,
        StingerLayout::SideBySide
    );

    classic_take(&r).await;
    r.wait_until_parked().await;

    // The side-by-side clip as classic: its graphic (the yellow marker, cut
    // out of the left half) on air, the program cutting where the matte
    // crosses half way.
    r.drain().await;
    let take = r
        .state
        .stinger_take(&r.flow_id, &r.mixer(), Some(1), None)
        .await
        .expect("downgraded take");
    assert_eq!(take.variant, StingerVariant::Classic);
    assert_eq!(take.downgraded_from, Some(StingerVariant::TrackMatte));
    let frames = r.collect(take.take_to_air_ms as u64 + 1600).await;
    let start = frames
        .iter()
        .find(|(_, f)| colour(px(f, 3, 3)) == Colour::Yellow)
        .map(|(t, _)| *t)
        .expect("the graphic never went on air");
    let cut = frames
        .iter()
        .find(|(t, f)| *t >= start && colour(px(f, 3 * W / 4, H / 2)) == Colour::Red)
        .map(|(t, _)| frame_index(*t, start))
        .expect("the program never cut");
    let report = r.wait_for_report(1).await;
    assert!(
        (14..=16).contains(&cut),
        "cut at frame {cut}, where the matte crosses half way; {report:?}"
    );
    // The matte half of the clip never shows: the graphic is cropped out.
    for (_, f) in &frames {
        assert_ne!(colour(px(f, W - 3, 3)), Colour::Other, "matte half on air");
    }
    assert_frames_arrived(&report, r.clip_frames(1).await);

    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// A mask-only clip on the CPU mixer plays as a classic mix across the
/// matte's movement. It has no graphic: its grey frames never go on air.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_downgraded_mask_never_shows_its_matte() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = start("cpu-mask", "cpu").await;
    // Black start frames are accepted (#1805, BLOCK_GUIDELINES "Mixer Start-Up Frames").
    r.wait_for_program(Colour::Red).await;
    r.drain().await;
    let take = r
        .state
        .stinger_take(&r.flow_id, &r.mixer(), Some(2), None)
        .await
        .expect("mask take");
    assert_eq!(take.variant, StingerVariant::Classic);
    assert_eq!(take.downgraded_from, Some(StingerVariant::MaskOnly));
    let frames = r.collect(take.take_to_air_ms as u64 + 1600).await;
    // Red, blue or a mix of the two; the mask's white or black is neither.
    for (t, f) in &frames {
        for x in (0..W).step_by(8) {
            let [red, green, blue, _] = px(f, x, H / 2);
            assert!(
                green < 80 && red.max(blue) > 100,
                "the mask is on air at {t} ns, x {x}: {:?}\n{}",
                [red, green, blue],
                r.mixer_pads().await
            );
        }
    }
    assert_eq!(
        colour(px(&frames.last().unwrap().1, W / 2, H / 2)),
        Colour::Blue,
        "the take ends on the new source"
    );
    let report = r.wait_for_report(2).await;
    assert_eq!(report.warning, None, "{report:?}");
    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// While a stinger is on air the take owns the program: fade-to-black is
/// refused rather than wiping the take's pads, and the program the take
/// ends on is on air with no fade-to-black flagged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn fade_to_black_waits_for_a_stinger() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = bounded_for("start", START_LIMIT, start("ftb", "cpu")).await;
    r.take(0).await.expect("take");
    let err = r
        .fade_to_black()
        .await
        .expect_err("fade-to-black during a stinger");
    assert!(err.to_string().contains("stinger"), "{err}");
    r.wait_for_report(0).await;
    let overlay =
        strom::blocks::builtin::vision_mixer::overlay::get_overlay_state(&r.flow_id, &r.mixer())
            .unwrap();
    assert!(
        !overlay
            .ftb_active
            .load(std::sync::atomic::Ordering::Relaxed),
        "fade-to-black flagged over a program on air"
    );
    r.drain().await;
    let frames = r.collect(200).await;
    assert_eq!(
        colour(px(&frames.last().unwrap().1, 3 * W / 4, H / 2)),
        Colour::Blue,
        "the take's new source is on air"
    );
    // Once the take is over, fade-to-black works.
    assert!(r.fade_to_black().await.unwrap());
    r.stop().await;
}

/// The park probe on a stinger clip's video path catches the one frame that
/// parks and takes itself off. Left on, it ran for every frame of every take;
/// it shows as the parked-frame count moving once per frame of the clip.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_take_plays_with_no_park_probe_on_its_path() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let tag = "oneshot";
    let r = bounded_for("start", START_LIMIT, start(tag, "cpu")).await;
    let player = strom::blocks::builtin::mediaplayer::MEDIA_PLAYER_REGISTRY
        .get(&strom::blocks::builtin::mediaplayer::MediaPlayerKey {
            flow_id: r.flow_id,
            block_id: format!("sting-{tag}"),
        })
        .unwrap();
    let parked = || {
        player
            .stinger
            .park
            .seen
            .load(std::sync::atomic::Ordering::Acquire)
    };
    let before = parked();
    r.take(0).await.expect("take");
    let report = r.wait_for_report(0).await;
    let n = r.clip_frames(0).await;
    assert_frames_arrived(&report, n);
    r.wait_until_parked().await;
    // The take plays the clip's frames, then the next clip is cued: at most
    // a frame parked for each cue, none for the frames that played.
    let moved = parked() - before;
    assert!(
        moved <= 2,
        "the park probe saw {moved} frames over a take of {n}: it stayed on the clip's path"
    );

    r.stop().await;
}

/// A clip whose first load never delivers a frame is loaded again, and then
/// parks. On the Windows runner `decodebin3` now and then never lets a
/// freshly loaded clip's stream through (issue #1069); without the second
/// load the stinger stayed unready for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_clip_that_delivers_no_frame_is_loaded_again() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("classic.mov");
    classic_clip(&clip);
    let tag = "stall";
    let r = start_edited(tag, "cpu", dir, vec![clip], |flow| {
        strom::blocks::builtin::mediaplayer::stall_next_clip_for_tests(
            flow.id,
            &format!("sting-{tag}"),
        );
    })
    .await;
    r.wait_until_parked().await;
    r.state
        .stinger_take(&r.flow_id, &r.mixer(), Some(0), None)
        .await
        .expect("a take of the clip loaded again");
    let report = r.wait_for_report(0).await;
    let n = r.clip_frames(0).await;
    assert_frames_arrived(&report, n);

    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// A flow stopped in the middle of a take releases its pipeline, and the
/// take left waiting for its clip's end does not touch the next run.
#[test]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
fn stopping_mid_take_releases_the_pipeline() {
    run_scenario(stopping_mid_take_releases_the_pipeline_body);
}

async fn stopping_mid_take_releases_the_pipeline_body() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let backend = if common::gl_available(GL_ELEMENTS) {
        "gpu"
    } else {
        "cpu"
    };
    let r = bounded_for("start", START_LIMIT, start("stop", backend)).await;
    let pipeline = {
        let pipelines = bounded("pipelines_read", r.state.pipelines_read()).await;
        pipelines.get(&r.flow_id).unwrap().pipeline().downgrade()
    };
    r.take(1).await.expect("take");
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert!(r.stinger_state_now().await.running);
    r.stop().await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while pipeline.upgrade().is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "the pipeline outlived a stop during a stinger take"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // The next run takes stingers as if nothing had happened.
    r.restart().await;
    r.wait_until_parked().await;
    assert!(!r.stinger_state_now().await.running);
    r.take(0).await.expect("take after restart");
    let report = r.wait_for_report(0).await;
    assert_frames_arrived(&report, r.clip_frames(0).await);
    r.stop().await;
}

/// A take whose request is dropped while it holds the mixer (the client went
/// away) still finishes and frees it: it completes, and the next take runs.
/// The request is dropped with the take held after its cue, just before it
/// programs the mixer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_dropped_take_request_still_frees_the_mixer() {
    if common::skip_known_ci_failure(
        &["macos"],
        "the stinger suite fails on the macOS runner, #1779",
    ) {
        return;
    }
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = start("dropped", "cpu").await;
    let mut events = r.state.events().subscribe();
    // Clip 1 is not the parked one, so its take cues it first.
    strom::state::hold_takes_for_tests(r.flow_id, true);
    let request = {
        let (state, flow, mixer) = (r.state.clone(), r.flow_id, r.mixer());
        tokio::spawn(async move { state.stinger_take(&flow, &mixer, Some(1), None).await })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while strom::state::takes_held_for_tests(r.flow_id) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the take never got there"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    request.abort();
    let ended = bounded("the dropped request", request).await;
    assert!(
        ended.is_err_and(|e| e.is_cancelled()),
        "the request must be dropped while its take is held"
    );
    strom::state::hold_takes_for_tests(r.flow_id, false);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match tokio::time::timeout_at(deadline.into(), events.recv()).await {
            Ok(Ok(strom_types::StromEvent::StingerCompleted { .. })) => break,
            Ok(Ok(strom_types::StromEvent::StingerFailed { reason, .. })) => {
                panic!("take failed: {reason}")
            }
            Ok(_) => continue,
            Err(_) => panic!("the dropped take never finished"),
        }
    }
    assert!(
        !r.state
            .stinger_state(&r.flow_id, &r.mixer())
            .await
            .unwrap()
            .running
    );
    r.state
        .stinger_take(&r.flow_id, &r.mixer(), Some(0), None)
        .await
        .expect("the next take runs");
    r.wait_for_report(0).await;
    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// A take whose flow restarts while it cues and analyses its clip gives up
/// without touching the new run: it neither programs the new mixer nor cuts
/// its program, and the next take on the new run lands as usual.
#[test]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
fn a_take_outlived_by_a_restart_leaves_the_new_run_alone() {
    run_scenario(a_take_outlived_by_a_restart_leaves_the_new_run_alone_body);
}

async fn a_take_outlived_by_a_restart_leaves_the_new_run_alone_body() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = bounded_for("start", START_LIMIT, start("restart", "cpu")).await;
    let mut events = r.state.events().subscribe();

    // Take A stops just before it programs the mixer; the flow restarts
    // under it there.
    strom::state::hold_takes_for_tests(r.flow_id, true);
    let take_a = {
        let (state, flow, mixer) = (r.state.clone(), r.flow_id, r.mixer());
        tokio::spawn(async move { state.stinger_take(&flow, &mixer, Some(1), None).await })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while strom::state::takes_held_for_tests(r.flow_id) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "take A never got there"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    r.stop().await;
    r.restart().await;
    r.wait_until_parked().await;
    strom::state::hold_takes_for_tests(r.flow_id, false);

    let err = bounded("take A", take_a)
        .await
        .unwrap()
        .expect_err("take A lost its flow");
    assert!(err.to_string().contains("restarted"), "{err}");
    let failed = loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("no StingerFailed for take A")
        {
            Ok(strom_types::StromEvent::StingerFailed {
                program_changed, ..
            }) => break program_changed,
            _ => continue,
        }
    };
    assert!(!failed, "take A changed the new run's program");
    let overlay =
        strom::blocks::builtin::vision_mixer::overlay::get_overlay_state(&r.flow_id, &r.mixer())
            .unwrap();
    assert_eq!(overlay.pgm_input(), Some(0), "take A cut the new run");
    assert!(!r.stinger_state_now().await.running);

    // Take B on the new run lands frame by frame.
    classic_take(&r).await;
    r.stop().await;
}

/// A classic clip whose frame at the cut point reaches the mixer late leaves
/// the cut uncovered on air. The take still runs (its plan is fixed before
/// the clip plays), but its report says so, and counts only the frames that
/// arrived in time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_late_cut_frame_is_reported() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = start("late", "cpu").await;
    r.state
        .stinger_set_clip_settings(
            &r.flow_id,
            &r.mixer(),
            0,
            None,
            strom_types::stinger::StingerClipSettings {
                cut_point_ms: Some(500),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Hold the take's first clip frame for a second on its way into the
    // mixer's graphic pad: every frame up to well past the cut point
    // arrives late.
    let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (probe_pad, probe) = {
        let pipelines = r.state.pipelines_read().await;
        let mixer = pipelines
            .get(&r.flow_id)
            .and_then(|m| m.pipeline().by_name(&format!("{}:mixer", r.mixer())))
            .expect("mixer");
        let feeder = mixer
            .sink_pads()
            .into_iter()
            .filter_map(|p| p.peer())
            .find(|peer| {
                peer.parent_element().is_some_and(|e| {
                    let name = e.name();
                    name.ends_with(":queue_stinger_fill") || name.ends_with(":videocrop_stinger")
                })
            })
            .expect("graphic pad feeder");
        let hold = std::sync::Arc::clone(&armed);
        let probe = feeder
            .add_probe(gstreamer::PadProbeType::BUFFER, move |_, _| {
                if hold.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    std::thread::sleep(std::time::Duration::from_millis(1000));
                }
                gstreamer::PadProbeReturn::Ok
            })
            .unwrap();
        (feeder, probe)
    };
    armed.store(true, std::sync::atomic::Ordering::Release);
    r.state
        .stinger_take(&r.flow_id, &r.mixer(), Some(0), None)
        .await
        .expect("take");
    let report = r.wait_for_report(0).await;
    probe_pad.remove_probe(probe);
    let n = r.clip_frames(0).await;
    assert!(
        report.warning.is_some(),
        "a late cut frame must not report a clean take: {report:?}"
    );
    assert!(
        report.frames_arrived < n,
        "late frames counted as arrived: {report:?}"
    );
    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// A clip frame is late only once the mixer has stopped waiting for it: its
/// timestamp plus the mixer's whole latency, upstream's as well as the
/// mixer's own `latency` property (#1858).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn lateness_is_measured_against_the_mixers_whole_latency() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = start("latency", "cpu").await;
    let (own_ms, whole_ms) = {
        let pipelines = r.state.pipelines_read().await;
        let mixer = pipelines
            .get(&r.flow_id)
            .and_then(|m| m.pipeline().by_name(&format!("{}:mixer", r.mixer())))
            .expect("mixer");
        let whole = mixer
            .downcast_ref::<gstreamer_base::Aggregator>()
            .and_then(|a| a.latency())
            .expect("the mixer's latency");
        let own = mixer.property::<u64>("latency") / 1_000_000;
        (own, whole.mseconds())
    };
    assert!(
        whole_ms > own_ms,
        "the live inputs add no latency, so this would test nothing: {whole_ms} ms"
    );
    r.state
        .stinger_take(&r.flow_id, &r.mixer(), Some(0), None)
        .await
        .expect("take");
    r.wait_for_report(0).await;
    let timing = strom::state::stinger_take_timing_for_tests(r.flow_id, &r.mixer())
        .expect("the take's timing");
    assert!(
        timing.contains(&format!("latency {whole_ms} ms,")),
        "margins must be measured against {whole_ms} ms, not the mixer's own {own_ms} ms: {timing}"
    );
    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// A take whose programming fails part way through, after it ended a
/// fade-to-black and keyed the pads, puts the old source back alone on air,
/// tells clients the fade-to-black ended, and leaves the mixer ready for the
/// next take.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_take_that_fails_to_program_leaves_the_old_source_on_air() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = start("halfprog", "cpu").await;
    r.state
        .stinger_set_clip_settings(
            &r.flow_id,
            &r.mixer(),
            0,
            None,
            strom_types::stinger::StingerClipSettings {
                cut_point_ms: Some(500),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // The old source on air first: a flow's first output frames show the
    // background, not the old source (#1143, #1550).
    r.wait_for_program(Colour::Red).await;
    assert!(r
        .state
        .fade_to_black(&r.flow_id, &r.mixer(), 0)
        .await
        .unwrap());
    let mut events = r.state.events().subscribe();

    strom::state::fail_stinger_programming_for_tests(r.flow_id, true);
    let err = r
        .state
        .stinger_take(&r.flow_id, &r.mixer(), Some(0), None)
        .await
        .expect_err("programming fails");
    strom::state::fail_stinger_programming_for_tests(r.flow_id, false);
    assert!(err.to_string().contains("on purpose"), "{err}");

    // The rollback has run. Frames the mixer made while the fade-to-black
    // held the program black, up to this point and one more frame (the one
    // it may have been making as the pads changed), are black on purpose:
    // they are not the old source and not a failure. Everything after is.
    let rolled_back_at = r
        .mixer_position_ns()
        .await
        .expect("the mixer's position after the failed take");
    let last_before = rolled_back_at + FRAME_NS;
    r.drain().await;

    // Past where the clip and its cut would have aired: the old source alone,
    // out of black, with no graphic and no cut.
    let frames = r.collect(1800).await;
    // For the failure messages: a slow runner (few frames, a short span) must
    // be told from an old source that is off air.
    let read = format!(
        "{} frames read, pts {:?} to {:?}, the failed take returned at mixer position \
         {rolled_back_at}",
        frames.len(),
        frames.first().map(|(t, _)| *t),
        frames.last().map(|(t, _)| *t),
    );
    let mut checked = 0;
    let mut off_air = Vec::new();
    for (t, f) in &frames {
        let right = px(f, 3 * W / 4, H / 2);
        let left = px(f, W / 4, H / 2);
        if *t <= last_before {
            // Names the case when it fails: a frame before the rollback
            // (a start-up or black frame) against one after it.
            if colour(right) != Colour::Red || colour(left) != Colour::Red {
                common::skip_notice(&format!(
                    "stinger 1550: frame at {t} is not the old source but was made before \
                     the rollback (mixer position {rolled_back_at}): right {right:?}, left {left:?}"
                ));
            }
            continue;
        }
        checked += 1;
        if colour(right) != Colour::Red || colour(left) != Colour::Red {
            off_air.push((*t, colour(right), right, colour(left), left));
        }
    }
    // Every such frame is listed: one at the start and a run to the end are
    // different faults.
    assert!(
        off_air.is_empty(),
        "the old source must stay on air, with no graphic, after a failed take: {} of \
         {checked} frames after the rollback are not red on both halves; {read}; (pts, right \
         colour, right RGBA, left colour, left RGBA): {off_air:?}",
        off_air.len()
    );
    assert!(
        checked >= 30,
        "only {checked} frames came after the rollback, at least 30 are needed; {read}"
    );
    let mut ftb_ended = false;
    while let Ok(event) = events.try_recv() {
        if let strom_types::StromEvent::VisionMixerFtbChanged { active: false, .. } = event {
            ftb_ended = true;
        }
    }
    assert!(ftb_ended, "clients were not told the fade-to-black ended");

    // The next take runs as usual.
    r.wait_until_parked().await;
    classic_take(&r).await;
    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// A clip that will not load costs the graphic, not the change: the take
/// fails, says so, and the program cuts to PVW anyway.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_clip_that_will_not_play_still_changes_the_program() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let r = start("broken", "cpu").await;
    let player = strom::blocks::builtin::mediaplayer::MEDIA_PLAYER_REGISTRY
        .get(&strom::blocks::builtin::mediaplayer::MediaPlayerKey {
            flow_id: r.flow_id,
            block_id: "sting-broken".to_string(),
        })
        .unwrap();
    let mut playlist = player.playlist_files();
    playlist.push("/nonexistent/strom-stinger-missing.mkv".to_string());
    player.set_playlist(playlist);

    let err = r
        .state
        .stinger_take(&r.flow_id, &r.mixer(), Some(3), None)
        .await
        .expect_err("a missing clip cannot play");
    assert!(err.to_string().contains("cut instead"), "{err}");
    let overlay =
        strom::blocks::builtin::vision_mixer::overlay::get_overlay_state(&r.flow_id, &r.mixer())
            .unwrap();
    assert_eq!(overlay.pgm_input(), Some(1), "the program cut to PVW");
    assert!(
        !r.state
            .stinger_state(&r.flow_id, &r.mixer())
            .await
            .unwrap()
            .running,
        "the failed take released the mixer"
    );
    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// Audio and video share the clip source's timing. A clip whose audio starts
/// before its video took the take's pinned start from whichever stream
/// reached the bridge first; when that was the audio, the graphic aired
/// 200 ms (six frames) after the frame the mixer was programmed for, cutting
/// its last frames, and the cut beneath it came early.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_clip_with_early_audio_lands_its_first_video_frame_on_the_take() {
    // Still runs on the Linux and Windows CI jobs.
    if common::skip_known_ci_failure(
        &["macos"],
        "the take loses frames on the macOS runner (22 of 30 arrived, worst margin -71 ms) \
         and warns that the program changed with no graphic over it, #1779",
    ) {
        return;
    }
    if !common::plugins_available(CODEC_ELEMENTS)
        || !common::plugins_available(&["audiotestsrc", "fakesink"])
    {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("classic_av.mov");
    classic_clip_with_early_audio(&clip, 200_000_000);
    let tag = "earlyaudio";
    let r = start_edited(tag, "cpu", dir, vec![clip], |flow| {
        let player = flow
            .blocks
            .iter_mut()
            .find(|b| b.id == format!("sting-{tag}"))
            .unwrap();
        player.properties.insert(
            "num_audio_tracks".to_string(),
            strom_types::PropertyValue::UInt(1),
        );
        flow.elements.push(strom_types::Element {
            id: "asink".to_string(),
            element_type: "fakesink".to_string(),
            properties: [
                ("sync", strom_types::PropertyValue::Bool(false)),
                ("async", strom_types::PropertyValue::Bool(false)),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
            position: [0.0, 0.0].into(),
            pad_properties: Default::default(),
        });
        flow.links.push(strom_types::element::Link {
            from: format!("sting-{tag}:audio_out"),
            to: "asink:sink".to_string(),
        });
    })
    .await;

    // Hold the take's first video frame at the bridge, so the audio let go
    // with it always reaches the shared timing first. Without the hold that
    // is a race either stream can win. The clip is parked, so the next
    // video sample is the take's.
    strom::blocks::builtin::mediaplayer::hold_bridge_for_tests(
        &format!("sting-{tag}"),
        "video",
        30,
    );

    classic_take(&r).await;

    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// A clip taken straight after it was added waits for the analysis the add
/// started instead of decoding the clip a second time: on a 4K ProRes clip
/// that second decode cost the take most of a second.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_clip_taken_straight_after_it_was_added_is_analysed_once() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("classic.mov");
    let added = dir.path().join("big.mov");
    classic_clip(&first);
    big_classic_clip(&added);
    let r = start_with("addtake", "cpu", dir, vec![first]).await;
    // The URI the stinger source plays the file by.
    let uri = strom::blocks::builtin::mediaplayer::normalize_uri(
        &added.to_string_lossy(),
        std::path::Path::new("/"),
    );

    let clip = r
        .state
        .stinger_add_clip(&r.flow_id, &r.mixer(), &added.to_string_lossy(), None)
        .await
        .expect("add");
    r.state
        .stinger_take(&r.flow_id, &r.mixer(), Some(clip.index), None)
        .await
        .expect("take");
    r.wait_for_report(clip.index).await;
    assert_eq!(
        strom::stinger::analysis::analysis_runs_for_tests(&uri),
        1,
        "the clip was decoded for analysis more than once"
    );

    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// A clip whose analysis fails is not decoded again on every state read:
/// the panel polls the state, and a clip no decoder here can play (ProRes
/// on a Mac whose VideoToolbox has no ProRes decoder) started a decode on
/// each poll, about twenty a second, without ever saying why. The failure
/// is on the clip, and a reload tries again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial_test::serial(stinger)]
async fn a_failed_analysis_is_kept_and_shown_until_a_reload() {
    if !common::plugins_available(CODEC_ELEMENTS) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("classic.mov");
    let broken = dir.path().join("broken.mov");
    classic_clip(&first);
    std::fs::write(&broken, vec![0x5au8; 64 * 1024]).unwrap();
    let r = start_with("failedanalysis", "cpu", dir, vec![first]).await;
    let uri = strom::blocks::builtin::mediaplayer::normalize_uri(
        &broken.to_string_lossy(),
        std::path::Path::new("/"),
    );

    let clip = r
        .state
        .stinger_add_clip(&r.flow_id, &r.mixer(), &broken.to_string_lossy(), None)
        .await
        .expect("add");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let error = loop {
        let s = r.state.stinger_state(&r.flow_id, &r.mixer()).await.unwrap();
        if let Some(e) = s.clips[clip.index].analysis_error.clone() {
            break e;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the failed analysis never showed on the clip: {:?}",
            s.clips[clip.index]
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert!(!error.is_empty());

    // The panel keeps polling; none of it decodes the clip again.
    for _ in 0..20 {
        r.state.stinger_state(&r.flow_id, &r.mixer()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        strom::stinger::analysis::analysis_runs_for_tests(&uri),
        1,
        "a failed analysis ran again on a state read"
    );

    r.state
        .stinger_reload(&r.flow_id, &r.mixer())
        .await
        .expect("reload");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while strom::stinger::analysis::analysis_runs_for_tests(&uri) < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "a reload did not analyse the failed clip again"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    r.state.stop_flow(&r.flow_id).await.unwrap();
}

/// A classic take that never shows its graphic says what it read (#2161): the
/// frame count, the timestamps, the take's window and both halves of the
/// frames around it. Here no frame is green and the read ends before the take.
/// Synthetic frames, no GStreamer, so no `gst::init`.
#[test]
fn a_classic_take_with_no_graphic_says_what_it_read() {
    let window = take_window_ns(
        "epoch_rt 1990 ms (known: true), latency 200 ms, take 2033..3033 ms, \
         mixer behind running time: Some(0) ms at the take",
    );
    assert_eq!(window, Some((2_033_000_000, 3_033_000_000)));

    let solid = |rgba: [u8; 4]| rgba.repeat((W * H) as usize);
    let red = [255, 0, 0, 255];
    let blue = [0, 0, 255, 255];
    // Output frames 55 to 60 of a 30 fps program; the take starts on frame 61.
    let frames: Vec<(u64, Vec<u8>)> = (55..=60u64)
        .map(|i| {
            let mut frame = solid(red);
            if i == 60 {
                // Right half blue, so the two sample points are told apart.
                for row in frame.chunks_mut((W * 4) as usize) {
                    row[(W * 2) as usize..].copy_from_slice(&solid(blue)[..(W * 2) as usize]);
                }
            }
            (i * FRAME_NS, frame)
        })
        .collect();

    let text = what_collect_saw(&frames, window);
    assert!(
        text.starts_with(
            "6 frames read, pts 1833333315 to 1999999980 ns; take 2033000000 to 3033000000 ns"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "frame -3 pts 1933333314: left Red [255, 0, 0, 255], right Red [255, 0, 0, 255]"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "frame -1 pts 1999999980: left Red [255, 0, 0, 255], right Blue [0, 0, 255, 255]"
        ),
        "{text}"
    );
    // Only the 3 frames before the take are listed.
    assert_eq!(text.matches("\n  frame ").count(), 3, "{text}");

    // With no window every frame is listed.
    let text = what_collect_saw(&frames, None);
    assert!(text.contains("take window not recorded"), "{text}");
    assert_eq!(text.matches("\n  frame ").count(), 6, "{text}");
}

/// The deadline helper the stinger tests wrap their awaited calls in fails a
/// stalled call with the test's and the call's name and the deadline (#1339).
/// Without it a stalled test ends only when the whole binary is killed, with
/// nothing saying which call it was in. A helper that dropped the deadline
/// would let the future run forever, so the guard here fails that case rather
/// than hanging. No GStreamer in it, so no `gst::init`.
#[tokio::test]
async fn a_stalled_call_is_reported_with_its_name_and_deadline() {
    let limit = std::time::Duration::from_millis(100);
    let guard = std::time::Duration::from_secs(30);

    let stalled = tokio::time::timeout(
        guard,
        within("never_returns", limit, std::future::pending::<()>()),
    )
    .await
    .expect("`within` did not apply its deadline to a call that never completes")
    .expect_err("a call that never completes cannot succeed");
    let message = stalled.to_string();
    assert!(message.contains("never_returns"), "no call name: {message}");
    assert!(message.contains("100ms"), "no deadline: {message}");
    // The test's name is the name of the thread the harness runs it on.
    if let Some(test) = std::thread::current().name() {
        assert!(message.contains(test), "no test name: {message}");
    }

    // A call that finishes in time passes its value through.
    let value = within("ready", limit, async { 7 }).await;
    assert_eq!(value.unwrap(), 7);
}

/// [`bounded_for`], the form the tests call, turns a stall into a panic
/// whose message names the call.
#[tokio::test]
async fn a_stalled_bounded_call_panics_with_its_name() {
    let limit = std::time::Duration::from_millis(100);
    let guard = std::time::Duration::from_secs(30);

    let task = tokio::spawn(bounded_for(
        "never_returns",
        limit,
        std::future::pending::<()>(),
    ));
    let error = tokio::time::timeout(guard, task)
        .await
        .expect("`bounded_for` did not apply its deadline")
        .expect_err("a call that never completes must not return");
    assert!(error.is_panic(), "the stall was not a panic: {error}");
    let payload = error.into_panic();
    let message = payload
        .downcast_ref::<String>()
        .expect("a formatted panic message");
    assert!(message.contains("never_returns"), "no call name: {message}");
    assert!(message.contains("100ms"), "no deadline: {message}");
}
