//! End-to-end test for the vision mixer shader FX engine.
//!
//! Builds a real vision mixer flow on the GPU (OpenGL) backend, starts it,
//! and exercises the FX surface: FX slot presence, applying looks (input +
//! master), shader wipe takes and master-FX takes. Runs on software GL
//! (llvmpipe, through a surfaceless EGL context on a headless Linux host) —
//! skips when the environment cannot actually create a GL context, unless
//! `STROM_REQUIRE_GL` is set (see `common::gl_available`).

use crate::common;

use std::collections::HashMap;
use std::io::Write;
use strom_types::effects::{EffectTarget, VideoEffect};
use strom_types::Flow;

const BLOCK_ID: &str = "vmfx";
/// The vision mixer's overlay state is process-global and keyed by block ID,
/// and the tests in this binary run concurrently, so each test needs its own.
const LETTERBOX_BLOCK_ID: &str = "vmfx-letterbox";

/// The GL elements a GPU vision mixer needs. `common::gl_available` skips or
/// fails on a missing one, and on a host that cannot create a GL context.
const GL_ELEMENTS: &[&str] = &["glvideomixerelement", "glshader", "gltestsrc"];

/// A flow with a single vision mixer block forced onto the GPU backend.
/// Inputs are left unlinked — force-live compositors output regardless.
fn build_vm_flow() -> Flow {
    let mut flow = Flow::new("vm_fx_test");
    flow.blocks.push(strom_types::BlockInstance {
        id: BLOCK_ID.to_string(),
        block_definition_id: "builtin.vision_mixer".to_string(),
        name: None,
        properties: {
            let mut p = HashMap::new();
            p.insert(
                "compositor_preference".to_string(),
                strom_types::PropertyValue::String("gpu".to_string()),
            );
            p.insert(
                "num_inputs".to_string(),
                strom_types::PropertyValue::UInt(2),
            );
            p
        },
        position: strom_types::block::Position { x: 100.0, y: 100.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn vision_mixer_fx_engine_end_to_end() {
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }

    let flow = build_vm_flow();

    let mut manager = common::manager::build(&flow)
        // GL was proven to render above, so a build or start failure here is the
        // GPU mixer breaking, not the environment. It must fail, not skip.
        .expect("GPU vision mixer pipeline builds");

    manager.start().expect("GPU vision mixer pipeline starts");

    // Wait until the mixer actually produces output (its position query
    // answers). A fixed sleep is not enough on cold software-GL CI runners,
    // where the first frame can take many seconds (GL context creation +
    // llvmpipe shader JIT) — and trigger_transition needs the mixer
    // position for its timebase, so taking before that errors.
    {
        use gstreamer::prelude::*;
        let mixer = manager
            .pipeline()
            .by_name(&format!("{}:mixer", BLOCK_ID))
            .expect("mixer in pipeline");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while mixer.query_position::<gstreamer::ClockTime>().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "mixer never produced output (position query still failing after 30s)"
            );
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
    }

    // FX engine must be detected on the GPU path with default enable_fx.
    assert!(
        manager.vision_mixer_fx_available(BLOCK_ID),
        "FX slots missing from GPU pipeline"
    );

    // Apply a look to input 0 and a master look — both must succeed and
    // report the clamped effect back.
    let applied = manager
        .set_vision_mixer_effect(
            BLOCK_ID,
            EffectTarget::Input(0),
            &VideoEffect::Pixelate { block_size: 9999.0 },
        )
        .expect("input look failed");
    assert_eq!(applied, VideoEffect::Pixelate { block_size: 200.0 });

    manager
        .set_vision_mixer_effect(
            BLOCK_ID,
            EffectTarget::Master,
            &VideoEffect::Vignette {
                amount: 0.5,
                softness: 0.5,
            },
        )
        .expect("master look failed");

    // Param-only change on the same kind (uniform swap path).
    manager
        .set_vision_mixer_effect(
            BLOCK_ID,
            EffectTarget::Input(0),
            &VideoEffect::Pixelate { block_size: 32.0 },
        )
        .expect("param-only update failed");

    // Invalid color must be rejected.
    assert!(manager
        .set_vision_mixer_effect(
            BLOCK_ID,
            EffectTarget::Input(1),
            &VideoEffect::ChromaKey {
                key_color: "green".to_string(),
                similarity: 0.3,
                smoothness: 0.1,
                spill: 0.5,
            },
        )
        .is_err());

    // Out-of-range input must be rejected (no such FX slot).
    assert!(manager
        .set_vision_mixer_effect(BLOCK_ID, EffectTarget::Input(7), &VideoEffect::None)
        .is_err());

    // Shader wipe take and master-FX take must run without error.
    manager
        .trigger_transition(BLOCK_ID, None, None, "wipe_left", 200)
        .expect("wipe take failed");
    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;

    manager
        .trigger_transition(BLOCK_ID, None, None, "glitch_cut", 200)
        .expect("glitch take failed");
    tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;

    // The master look and the take envelope run on independent PGM slots:
    // the vignette look must still sit on fx_pgm (a take must not evict
    // it) and the glitch envelope on fx_pgm_take.
    {
        use gstreamer::prelude::*;
        let look = manager
            .pipeline()
            .by_name(&format!("{}:fx_pgm", BLOCK_ID))
            .expect("fx_pgm slot missing");
        let frag = look
            .property::<Option<String>>("fragment")
            .unwrap_or_default();
        assert!(
            frag.contains("u_amount"),
            "master look evicted from fx_pgm by the FX take; fragment now: {}",
            &frag[..frag.len().min(120)]
        );
        let take = manager
            .pipeline()
            .by_name(&format!("{}:fx_pgm_take", BLOCK_ID))
            .expect("fx_pgm_take slot missing");
        let frag = take
            .property::<Option<String>>("fragment")
            .unwrap_or_default();
        assert!(
            frag.contains("envelope"),
            "glitch envelope not on fx_pgm_take; fragment now: {}",
            &frag[..frag.len().min(120)]
        );
    }

    // The pipeline must still be alive and rolling after the FX work —
    // a shader compile failure would have posted an error and torn it down.
    use gstreamer::prelude::ElementExtManual;
    assert_eq!(
        manager.pipeline().current_state(),
        gstreamer::State::Playing,
        "pipeline died during FX"
    );

    manager.stop().expect("stop failed");
    drop(manager);
}

/// Reproduction/regression test for wipes between two letterboxed sources
/// (e.g. 2.40:1 and 2.34:1 on a 16:9 canvas) — the production case where
/// wipes read as hard switches. Renders a white and a red letterboxed
/// source through the GPU mixer, runs wipes in both orientations and
/// asserts mid-wipe frames contain a substantial amount of BOTH sources
/// (i.e. the wipe actually animates instead of switching).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn wipe_between_letterboxed_sources_animates() {
    // Still runs on Linux (GL required), and on Windows only if the runner makes a GL context.
    if common::skip_known_ci_failure(
        &["macos"],
        "the wipe does not animate on the macOS runner, #1498",
    ) {
        return;
    }
    use gstreamer::prelude::*;
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }

    let mut flow = Flow::new("vm_letterbox_wipe");
    flow.blocks.push(strom_types::BlockInstance {
        id: LETTERBOX_BLOCK_ID.to_string(),
        block_definition_id: "builtin.vision_mixer".to_string(),
        name: None,
        properties: {
            let mut p = HashMap::new();
            p.insert(
                "compositor_preference".to_string(),
                strom_types::PropertyValue::String("gpu".to_string()),
            );
            p.insert(
                "num_inputs".to_string(),
                strom_types::PropertyValue::UInt(2),
            );
            // 640x360 canvas: the 640-wide letterboxed sources land
            // unscaled, mirroring production geometry at a GL cost a CI
            // runner renders in real time. A runner that cannot keep up
            // turns the wipe into a cut: the mixer runs to the clock, the
            // rendering take slot falls behind it, and the mixer drops every
            // masked frame as late and keeps the last unmasked one on screen.
            p.insert(
                "pgm_resolution".to_string(),
                strom_types::PropertyValue::String("640x360".to_string()),
            );
            p.insert(
                "multiview_resolution".to_string(),
                strom_types::PropertyValue::String("320x180".to_string()),
            );
            p
        },
        position: strom_types::block::Position { x: 100.0, y: 100.0 },
        runtime_data: None,
        computed_external_pads: None,
    });

    let elem =
        |id: &str, ty: &str, props: Vec<(&str, strom_types::PropertyValue)>| strom_types::Element {
            id: id.to_string(),
            element_type: ty.to_string(),
            properties: props.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            position: [0.0, 0.0].into(),
            pad_properties: HashMap::new(),
        };
    use strom_types::PropertyValue as PV;
    // White 2.40:1 source and red 2.34:1 source (production geometry).
    flow.elements.push(elem(
        "src0",
        "videotestsrc",
        vec![
            ("pattern", PV::String("white".into())),
            ("is-live", PV::Bool(true)),
        ],
    ));
    flow.elements.push(elem(
        "caps0",
        "capsfilter",
        vec![(
            "caps",
            PV::String("video/x-raw,width=640,height=266,framerate=30/1".into()),
        )],
    ));
    flow.elements.push(elem(
        "src1",
        "videotestsrc",
        vec![
            ("pattern", PV::String("red".into())),
            ("is-live", PV::Bool(true)),
        ],
    ));
    flow.elements.push(elem(
        "caps1",
        "capsfilter",
        vec![(
            "caps",
            PV::String("video/x-raw,width=640,height=274,framerate=30/1".into()),
        )],
    ));
    flow.elements.push(elem(
        "pgmsink",
        "appsink",
        vec![
            ("sync", PV::Bool(false)),
            // Moot once the wipe test installs callbacks that pull every sample.
            ("max-buffers", PV::UInt(1)),
            ("drop", PV::Bool(true)),
        ],
    ));
    for (from, to) in [
        ("src0:src", "caps0:sink"),
        ("caps0:src", "vmfx-letterbox:video_in_0"),
        ("src1:src", "caps1:sink"),
        ("caps1:src", "vmfx-letterbox:video_in_1"),
    ] {
        flow.links.push(strom_types::Link {
            from: from.to_string(),
            to: to.to_string(),
        });
    }
    common::download::link_through_download(
        &mut flow,
        "pgm",
        "vmfx-letterbox:pgm_out",
        "pgmsink:sink",
    );

    // The vision mixer re-fits a source's rect to its aspect once the source's
    // caps arrive, from the GLib main context (as in the running server). This
    // test is a tokio test, so nothing would iterate that context: run it.
    let main_loop = gstreamer::glib::MainLoop::new(None, false);
    let main_loop_thread = {
        let ml = main_loop.clone();
        std::thread::spawn(move || ml.run())
    };

    let mut manager = common::manager::build(&flow)
        // GL was proven to render above: fail, do not skip.
        .expect("GPU vision mixer pipeline builds");
    manager.start().expect("GPU vision mixer pipeline starts");

    // Let caps probes settle so pads get their aspect-fitted rects.
    tokio::time::sleep(tokio::time::Duration::from_millis(1500)).await;

    let appsink = manager
        .pipeline()
        .by_name("pgmsink")
        .expect("appsink in pipeline")
        .downcast::<gstreamer_app::AppSink>()
        .expect("appsink type");

    // Fraction of pixels that are white-ish / red-ish in a frame.
    let fractions_of = |sample: &gstreamer::Sample| -> (f64, f64) {
        let caps = sample.caps().expect("caps");
        let s = caps.structure(0).unwrap();
        let w = s.get::<i32>("width").unwrap() as usize;
        let h = s.get::<i32>("height").unwrap() as usize;
        let format = s.get::<&str>("format").unwrap().to_string();
        let buffer = sample.buffer().expect("buffer");
        let map = buffer.map_readable().expect("map");
        // RGBA or BGRx-ish 4-byte formats: identify R/B channel offsets.
        let (ri, gi, bi) = match format.as_str() {
            "RGBA" | "RGBx" => (0usize, 1usize, 2usize),
            "BGRA" | "BGRx" => (2, 1, 0),
            other => panic!("unexpected PGM format {}", other),
        };
        // Sample every STRIDE-th pixel rather than all of them. These are flat
        // colour fields, so the fractions are unchanged, but the scan runs in a
        // sixteenth of the time — and this loop runs unoptimised under `cargo
        // test`, between two pulls from an appsink set to `max-buffers=1
        // drop=true`. A slow scan there is not merely slow: the wipe being
        // measured lasts two seconds, and a scan that outlasts it makes the
        // observer skip from the frame before the wipe to the frame after it and
        // conclude the wipe never animated.
        const STRIDE: usize = 4;
        let mut white = 0u64;
        let mut red = 0u64;
        let mut total = 0u64;
        for px in map.as_chunks::<4>().0.iter().take(w * h).step_by(STRIDE) {
            let (r, g, b) = (px[ri], px[gi], px[bi]);
            if r > 200 && g > 200 && b > 200 {
                white += 1;
            } else if r > 200 && g < 80 && b < 80 {
                red += 1;
            }
            total += 1;
        }
        let total = total.max(1) as f64;
        (white as f64 / total, red as f64 / total)
    };

    // Debug aid: verify the source branches are actually linked.
    for name in ["vmfx-letterbox:queue_0", "vmfx-letterbox:queue_1"] {
        let q = manager.pipeline().by_name(name).expect(name);
        let linked = q.static_pad("sink").map(|p| p.is_linked()).unwrap_or(false);
        eprintln!("{} sink linked: {}", name, linked);
    }

    // Opening picture: wait for the mixer to be composing PGM, not merely for a
    // frame to exist. A cold software-GL CI runner takes many seconds to reach
    // steady state (GL context creation + llvmpipe shader JIT), and the frames it
    // emits on the way there are black — the compositor is running before the
    // source pads have delivered anything. The fixed settle sleep above is not a
    // guarantee, so poll for the picture itself rather than asserting on whichever
    // frame happens to arrive first. The picture must also be letterboxed, not
    // stretched over the whole canvas: the source's aspect-fitted rect is applied
    // once its caps arrive, and a take started before that has its layout
    // re-applied under it mid-wipe.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let (w0, r0) = loop {
        if let Some(s) = appsink.try_pull_sample(gstreamer::ClockTime::from_mseconds(500)) {
            let f = fractions_of(&s);
            if f.0 > 0.5 && f.0 < 0.9 {
                break f;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "PGM never settled on the letterboxed white source within 30s, last frame white={:.2} red={:.2}",
                f.0,
                f.1
            );
        } else {
            assert!(
                std::time::Instant::now() < deadline,
                "no PGM frame within 30s of start"
            );
        }
    };
    assert!(w0 > 0.5, "PGM should start mostly white, got {}", w0);
    assert!(r0 < 0.05, "no red expected before take, got {}", r0);

    // Watch a wipe to completion: look at every PGM frame the sink receives,
    // record whether any frame showed a substantial amount of BOTH sources (the
    // wipe animated rather than hard-switching), and stop once the picture
    // settles on the incoming source. Watching the whole window instead of
    // sampling at fixed wall-clock offsets keeps the test honest on slow
    // runners, where a single "mid-wipe" sample can land after the wipe already
    // finished.
    //
    // "Every frame" is the point (#1498). Pulling from an appsink set to
    // `max-buffers=1 drop=true` loses whatever arrives while the scan of the
    // previous frame is still running, and the wipe lasts two seconds, so a
    // slow macOS runner could skip from the last frame before the wipe to the
    // first after it. So from here a callback on the sink hands a copy of each
    // frame (the callback only copies, it does not scan, so it never holds the
    // streaming thread back) to a channel, and the scan below reads the channel
    // in order, however far behind the pipeline it runs. The callback reaches
    // the sink through its argument, not through a captured reference.
    let (frame_tx, frame_rx) =
        std::sync::mpsc::channel::<(Option<gstreamer::ClockTime>, gstreamer::Sample)>();
    appsink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Eos)?;
                if let (Some(buffer), Some(caps)) = (sample.buffer(), sample.caps_owned()) {
                    let pts = buffer.pts();
                    let copy = gstreamer::Sample::builder()
                        .buffer(&buffer.copy())
                        .caps(&caps)
                        .build();
                    // The receiver is gone once the test has finished.
                    let _ = frame_tx.send((pts, copy));
                }
                Ok(gstreamer::FlowSuccess::Ok)
            })
            .build(),
    );

    let observe_wipe = |label: &str, incoming_is_red: bool| -> (bool, f64, f64, u32, u32) {
        // Frames queued before the take are the old picture: skip them, so the
        // scan starts at the take and does not spend the window on a backlog.
        while frame_rx.try_recv().is_ok() {}
        // The window is measured in stream time, so a scan that runs behind the
        // pipeline does not eat it. The wall-clock limit only stops a hang.
        let hard_deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let window = gstreamer::ClockTime::from_seconds(10);
        let mut first_pts: Option<gstreamer::ClockTime> = None;
        let mut last_pts: Option<gstreamer::ClockTime> = None;
        let mut max_gap = gstreamer::ClockTime::ZERO;
        let (mut frames, mut mixed_frames) = (0u32, 0u32);
        let mut saw_both = false;
        let mut last = (0.0, 0.0);
        while std::time::Instant::now() < hard_deadline {
            let Ok((pts, s)) = frame_rx.recv_timeout(std::time::Duration::from_millis(500)) else {
                continue;
            };
            if let Some(pts) = pts {
                let first = *first_pts.get_or_insert(pts);
                if let Some(prev) = last_pts {
                    max_gap = max_gap.max(pts.saturating_sub(prev));
                }
                last_pts = Some(pts);
                if pts.saturating_sub(first) > window {
                    break;
                }
            }
            frames += 1;
            let f = fractions_of(&s);
            if f.0 > 0.10 && f.1 > 0.10 {
                saw_both = true;
                mixed_frames += 1;
            }
            last = f;
            let (incoming, outgoing) = if incoming_is_red {
                (f.1, f.0)
            } else {
                (f.0, f.1)
            };
            // Settled on the incoming source after animating — done. (A
            // hard-switch regression never sets saw_both and runs out the
            // window, failing the animation assert by the caller.)
            if saw_both && incoming > 0.5 && outgoing < 0.05 {
                break;
            }
        }
        // Evidence for #1498: if no frame showed both colours, these say whether
        // the sink saw the wipe at all (frames and PTS span cover the 2 s) or
        // the mixer never rendered it (few frames, one large PTS gap).
        //
        // Written to stderr directly: libtest captures only the print macros
        // for a passing test, and CI runs without `--nocapture`, so `eprintln!`
        // would never reach the logs of a green run.
        let _ = writeln!(
            std::io::stderr(),
            "{} wipe: {} frames scanned, {} with both colours, pts {:?}..{:?}, largest pts gap {:?}",
            label,
            frames,
            mixed_frames,
            first_pts,
            last_pts,
            max_gap
        );
        (saw_both, last.0, last.1, frames, mixed_frames)
    };

    // --- classic orientation: 2.40:1 -> 2.34:1 (outgoing does not cover) ---
    manager
        .trigger_transition(LETTERBOX_BLOCK_ID, None, None, "wipe_left", 2000)
        .expect("wipe 0->1");
    // Mirror the API handler: persist the PGM/PVW swap after the take —
    // trigger_transition reads the authoritative bus state from overlay
    // state, so without this the next take would re-run the same pair.
    manager
        .update_vision_mixer_after_take(LETTERBOX_BLOCK_ID, Some(1), Some(0), 2)
        .expect("after take 0->1");
    let (animated, w_end, r_end, frames1, mixed1) = observe_wipe("classic", true);
    let _ = writeln!(
        std::io::stderr(),
        "classic wipe: animated={} end white={:.2} red={:.2}",
        animated,
        w_end,
        r_end
    );
    assert!(r_end > 0.5, "wipe 0->1 should end on red, got {}", r_end);
    assert!(
        w_end < 0.05,
        "white should be gone after 0->1, got {}",
        w_end
    );
    assert!(
        animated,
        "classic wipe should animate (no frame showed both sources): {} frames scanned, {} mixed",
        frames1, mixed1
    );

    // --- inverted orientation: 2.34:1 -> 2.40:1 (outgoing covers) ---
    manager
        .trigger_transition(LETTERBOX_BLOCK_ID, None, None, "wipe_left", 2000)
        .expect("wipe 1->0");
    manager
        .update_vision_mixer_after_take(LETTERBOX_BLOCK_ID, Some(0), Some(1), 2)
        .expect("after take 1->0");
    let (animated2, w_end2, r_end2, frames2, mixed2) = observe_wipe("inverted", false);
    let _ = writeln!(
        std::io::stderr(),
        "inverted wipe: animated={} end white={:.2} red={:.2}",
        animated2,
        w_end2,
        r_end2
    );
    // Debug: pad + fx state at the broken end state.
    let mixer = manager
        .pipeline()
        .by_name("vmfx-letterbox:mixer")
        .expect("mixer");
    for i in 0..2 {
        let pad = mixer.static_pad(&format!("sink_{}", i)).unwrap();
        eprintln!(
            "pad{}: alpha={:.2} zorder={} rect=({},{},{},{})",
            i,
            pad.property::<f64>("alpha"),
            pad.property::<u32>("zorder"),
            pad.property::<i32>("xpos"),
            pad.property::<i32>("ypos"),
            pad.property::<i32>("width"),
            pad.property::<i32>("height"),
        );
    }
    for i in 0..2 {
        let fx = manager
            .pipeline()
            .by_name(&format!("vmfx-letterbox:fx_take_{}", i))
            .unwrap();
        let u = fx.property::<Option<gstreamer::Structure>>("uniforms");
        eprintln!("fx_take_{} uniforms: {:?}", i, u.map(|s| s.to_string()));
    }
    assert!(
        w_end2 > 0.5,
        "wipe 1->0 should end on white, got {}",
        w_end2
    );
    assert!(
        r_end2 < 0.05,
        "red should be gone after 1->0, got {}",
        r_end2
    );
    assert!(
        animated2,
        "inverted wipe should animate (no frame showed both sources): {} frames scanned, {} mixed",
        frames2, mixed2
    );

    manager.stop().expect("stop");
    drop(manager);
    main_loop.quit();
    main_loop_thread.join().expect("main loop thread");
}

/// A take index for `trigger_transition`, which takes `usize` on main and
/// `Option<usize>` once #806 lands. Either signature accepts this.
fn idx<T: From<usize>>(i: usize) -> T {
    T::from(i)
}

/// A master-FX take out of a PiP runs the take through the PiP-aware path,
/// which animates the pads and lays the full-frame envelope over them. The
/// envelope is what lands on air, so the take must report the effect, as the
/// plain-input path does — not the pad morph underneath it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn master_fx_take_out_of_a_pip_reports_the_effect() {
    use gstreamer::prelude::*;
    gstreamer::init().unwrap();

    if !common::gl_available(GL_ELEMENTS) {
        return;
    }

    // Its own block id, so this test never reads another test's mixer.
    const PIP_BLOCK_ID: &str = "vmfx_pip";
    let mut flow = build_vm_flow();
    flow.blocks[0].id = PIP_BLOCK_ID.to_string();
    for (k, v) in [
        ("num_pips", "1"),
        ("initial_pgm_source", "pip:0"),
        ("initial_pvw_source", "input:1"),
    ] {
        flow.blocks[0].properties.insert(
            k.to_string(),
            strom_types::PropertyValue::String(v.to_string()),
        );
    }

    let mut manager = common::manager::build(&flow).expect("build GPU pipeline");
    manager.start().expect("start GPU pipeline");

    let mixer = manager
        .pipeline()
        .by_name(&format!("{}:mixer", PIP_BLOCK_ID))
        .expect("mixer in pipeline");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while mixer.query_position::<gstreamer::ClockTime>().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "mixer never produced output (position query still failing after 30s)"
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    assert!(
        manager.vision_mixer_fx_available(PIP_BLOCK_ID),
        "FX slots missing from GPU pipeline"
    );

    // PiP 0: input 1 full frame, punched in 2x.
    let mut crop = strom_types::vision_mixer::PipTransforms::new();
    crop.insert(
        1,
        strom_types::vision_mixer::SourceCrop {
            left: 0.25,
            top: 0.25,
            right: 0.25,
            bottom: 0.25,
        },
    );
    manager
        .apply_vision_mixer_pip_config(PIP_BLOCK_ID, 0, Some(1), vec![], crop)
        .expect("pip config");

    let result = manager.trigger_transition(PIP_BLOCK_ID, idx(0), idx(1), "glitch_cut", 200);

    manager.stop().expect("stop");
    strom::blocks::builtin::vision_mixer::overlay::unregister_flow(&flow.id);
    drop(manager);

    let (_, _, _, kind) = result.expect("glitch take out of a PiP");
    assert_eq!(kind, "glitch_cut");
}

/// The GPU builder must install the per-input media-age probes, as the CPU
/// builder does: a live input reads young, one that stalls without EOS reads
/// old, and an unlinked one reads null. The CPU flavour of this test lives in
/// `vision_mixer_signals_test`; it cannot see the GPU builder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn gpu_mixer_reports_media_age_per_input() {
    use gstreamer::prelude::*;
    use strom_types::PropertyValue as PV;
    gstreamer::init().unwrap();

    if !common::gl_available(GL_ELEMENTS) {
        return;
    }

    // Its own block id, so this test never reads another test's mixer.
    const AGE_BLOCK_ID: &str = "vmfx_age";
    let mut flow = build_vm_flow();
    flow.blocks[0].id = AGE_BLOCK_ID.to_string();
    flow.blocks[0]
        .properties
        .insert("num_inputs".to_string(), PV::UInt(3));
    let elem = |id: &str, ty: &str, props: Vec<(&str, PV)>| strom_types::Element {
        id: id.to_string(),
        element_type: ty.to_string(),
        properties: props.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    };
    // Input 0 live, input 1 live behind a valve, input 2 unlinked.
    for i in 0..2 {
        flow.elements.push(elem(
            &format!("src{}", i),
            "videotestsrc",
            vec![("is-live", PV::Bool(true))],
        ));
        flow.elements.push(elem(
            &format!("caps{}", i),
            "capsfilter",
            vec![(
                "caps",
                PV::String("video/x-raw,width=320,height=180,framerate=30/1".into()),
            )],
        ));
        flow.links.push(strom_types::Link {
            from: format!("caps{}:src", i),
            to: format!("{}:video_in_{}", AGE_BLOCK_ID, i),
        });
    }
    flow.elements.push(elem("valve1", "valve", vec![]));
    for (from, to) in [
        ("src0:src", "caps0:sink"),
        ("src1:src", "valve1:sink"),
        ("valve1:src", "caps1:sink"),
    ] {
        flow.links.push(strom_types::Link {
            from: from.to_string(),
            to: to.to_string(),
        });
    }
    for block in &mut flow.blocks {
        if let Some(builder) = strom::blocks::builtin::get_builder(&block.block_definition_id) {
            block.computed_external_pads = builder.get_external_pads(&block.properties);
        }
    }

    let mut manager = common::manager::build(&flow).expect("build GPU pipeline");
    manager.start().expect("start GPU pipeline");

    let mixer = manager
        .pipeline()
        .by_name(&format!("{}:mixer", AGE_BLOCK_ID))
        .expect("mixer in pipeline");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while mixer.query_position::<gstreamer::ClockTime>().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "mixer never produced output (position query still failing after 30s)"
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    manager
        .pipeline()
        .by_name("valve1")
        .expect("valve1")
        .set_property("drop", true);
    // Frames already queued past the valve keep reaching the mixer for a
    // while, longer on a loaded runner, so wait for the gap instead of a
    // fixed time.
    let s =
        strom::blocks::builtin::vision_mixer::overlay::get_overlay_state(&flow.id, AGE_BLOCK_ID)
            .expect("overlay state registered");
    let read =
        || -> Vec<Option<u64>> { (0..s.num_inputs).map(|i| s.input_media_age_ms(i)).collect() };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut a = read();
    while !matches!((a[0], a[1]), (Some(live), Some(stalled)) if stalled >= live + 1500)
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        a = read();
    }

    manager.stop().expect("stop");
    strom::blocks::builtin::vision_mixer::overlay::unregister_flow(&flow.id);
    drop(manager);

    let (live, stalled) = (
        a[0].expect("input 0 delivered"),
        a[1].expect("input 1 delivered"),
    );
    assert!(
        stalled >= live + 1500,
        "stalled input 1 must read at least 1.5 s older than live input 0: {:?}",
        a
    );
    assert_eq!(a[2], None, "unlinked input 2 never delivered: {:?}", a);
}
