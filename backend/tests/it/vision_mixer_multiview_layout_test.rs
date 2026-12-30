//! The vision mixer's `multiview_layout` property on a running CPU mixer
//! (#1967): the grid the state route reports against the compositor pads, and
//! the program output, which the layout must not touch.

use crate::common;

use axum::extract::{Path, State};
use gstreamer::prelude::*;
use std::collections::HashMap;
use strom::blocks::builtin::vision_mixer::overlay::get_overlay_state;
use strom::gst::pipeline::PipelineManager;
use strom::state::AppState;
use strom_types::{Flow, PropertyValue};

const BLOCK: &str = "vm-layout";

fn element(id: &str, ty: &str, props: Vec<(&str, PropertyValue)>) -> strom_types::Element {
    strom_types::Element {
        id: id.to_string(),
        element_type: ty.to_string(),
        properties: props.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    }
}

fn text(s: &str) -> PropertyValue {
    PropertyValue::String(s.to_string())
}

/// A CPU vision mixer with a 1280x720 multiview, static colour bars of
/// `source` size on its first `sources` inputs, and an appsink on PGM.
fn build_flow(
    inputs: usize,
    pips: usize,
    layout: &str,
    sources: usize,
    source: (u32, u32),
) -> Flow {
    let mut flow = Flow::new("vm_multiview_layout_test");
    let properties = HashMap::from([
        ("compositor_preference".to_string(), text("cpu")),
        ("num_inputs".to_string(), PropertyValue::UInt(inputs as u64)),
        ("num_pips".to_string(), PropertyValue::UInt(pips as u64)),
        ("multiview_layout".to_string(), text(layout)),
        ("pgm_resolution".to_string(), text("320x180")),
        ("multiview_resolution".to_string(), text("1280x720")),
    ]);
    // The static definition has fewer inputs than some of these mixers.
    let computed_external_pads = strom::blocks::builtin::get_builder("builtin.vision_mixer")
        .and_then(|builder| builder.get_external_pads(&properties));
    flow.blocks.push(strom_types::BlockInstance {
        id: BLOCK.to_string(),
        block_definition_id: "builtin.vision_mixer".to_string(),
        name: None,
        properties,
        position: strom_types::block::Position { x: 100.0, y: 100.0 },
        runtime_data: None,
        computed_external_pads,
    });

    let mut links = Vec::new();
    let caps = format!(
        "video/x-raw,width={},height={},framerate=30/1",
        source.0, source.1
    );
    for i in 0..sources {
        flow.elements.push(element(
            &format!("src{i}"),
            "videotestsrc",
            vec![
                ("pattern", text("smpte75")),
                ("is-live", PropertyValue::Bool(true)),
            ],
        ));
        flow.elements.push(element(
            &format!("caps{i}"),
            "capsfilter",
            vec![("caps", text(&caps))],
        ));
        links.push((format!("src{i}:src"), format!("caps{i}:sink")));
        links.push((format!("caps{i}:src"), format!("{BLOCK}:video_in_{i}")));
    }
    let pgm_convert = element("pgmconv", "videoconvert", vec![]);
    flow.elements.push(pgm_convert);
    flow.elements.push(element(
        "pgmcaps",
        "capsfilter",
        vec![("caps", text("video/x-raw,format=RGBA"))],
    ));
    flow.elements.push(element(
        "pgmsink",
        "appsink",
        vec![
            ("sync", PropertyValue::Bool(false)),
            ("max-buffers", PropertyValue::UInt(1)),
            ("drop", PropertyValue::Bool(true)),
        ],
    ));
    flow.elements.push(element(
        "mvsink",
        "fakesink",
        vec![("sync", PropertyValue::Bool(false))],
    ));
    links.push((format!("{BLOCK}:pgm_out"), "pgmconv:sink".to_string()));
    links.push(("pgmconv:src".to_string(), "pgmcaps:sink".to_string()));
    links.push(("pgmcaps:src".to_string(), "pgmsink:sink".to_string()));
    let multiview_out = format!("{BLOCK}:multiview_out");
    links.push((multiview_out, "mvsink:sink".to_string()));
    for (from, to) in links {
        flow.links.push(strom_types::Link { from, to });
    }
    flow
}

fn build(flow: &Flow) -> PipelineManager {
    gstreamer::init().unwrap();
    // The vision mixer's converters ask for the detected GPU mode, which
    // panics if nothing has probed for it.
    strom::gpu::detect_gpu_capabilities();
    common::manager::build(flow).expect("CPU vision mixer pipeline should build")
}

fn pad_int(manager: &PipelineManager, element: &str, pad: &str, name: &str) -> i64 {
    let props = manager
        .get_pad_properties(&format!("{BLOCK}:{element}"), pad)
        .unwrap_or_else(|e| panic!("properties of {element}:{pad}: {e}"));
    match props.get(name) {
        Some(PropertyValue::Int(v)) => *v,
        Some(PropertyValue::UInt(v)) => *v as i64,
        other => panic!("{element}:{pad} {name} is {other:?}"),
    }
}

/// Position and size of a pad.
fn pad_rect(manager: &PipelineManager, element: &str, pad: &str) -> (i64, i64, i64, i64) {
    let get = |name| pad_int(manager, element, pad, name);
    (get("xpos"), get("ypos"), get("width"), get("height"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn the_state_route_reports_the_grid_on_screen() {
    let dir = tempfile::tempdir().unwrap();
    let app = AppState::with_json_storage(
        dir.path().join("flows.json"),
        dir.path().join("blocks.json"),
        dir.path().join("media"),
        vec![],
        "all".to_string(),
        vec![],
        false,
        false,
    );
    for (inputs, pips, layout) in [
        (2, 0, "fill"),
        (2, 1, "fill"),
        (3, 0, "fill"),
        (5, 0, "standard"),
        (4, 1, "fill"),
        (5, 0, "fill"),
        (5, 1, "fill"),
        (7, 1, "fill"),
        (8, 0, "fill"),
        (12, 0, "fill"),
        (12, 1, "fill"),
        (13, 0, "fill"),
        (16, 1, "fill"),
    ] {
        let case = format!("{inputs} inputs, {pips} PiPs, {layout}");
        let mut manager = build(&build_flow(inputs, pips, layout, 0, (320, 180)));
        manager.start().expect("CPU vision mixer should start");
        let flow_id = manager.flow_id();

        let response = strom::api::flows::get_vision_mixer_state(
            State(app.clone()),
            Path((flow_id, BLOCK.to_string())),
        )
        .await
        .unwrap_or_else(|(status, _)| panic!("{case}: state route answered {status}"));
        let grid = response.0.multiview_grid.expect("a grid in the state");
        assert_eq!((grid.inputs, grid.pips), (inputs, pips), "{case}");

        let overlay = get_overlay_state(&flow_id, BLOCK).expect("overlay state");
        // Where the compositor puts each input tile.
        let mut tiles: Vec<(i64, i64)> = Vec::new();
        for i in 0..inputs {
            let pad = pad_rect(&manager, "mv_comp", &format!("sink_{i}"));
            let (x, y, w, h) = overlay.layout.thumbnail_rects[i].as_ints();
            assert_eq!(
                pad,
                (x.into(), y.into(), w.into(), h.into()),
                "{case}: tile {i} is not where the overlay draws it"
            );
            tiles.push((pad.0, pad.1));
        }
        // PiP tiles follow the inputs in the same grid.
        for r in &overlay.layout.pip_tile_rects {
            let (x, y, _, _) = r.as_ints();
            tiles.push((x.into(), y.into()));
        }
        let columns = tiles.iter().filter(|t| t.1 == tiles[0].1).count();
        let mut rows: Vec<i64> = tiles.iter().map(|t| t.1).collect();
        rows.dedup();
        assert_eq!((grid.columns, grid.rows), (columns, rows.len()), "{case}");

        manager.stop().expect("stop");
    }
}

/// What one layout put on air and in the first multiview tile.
struct OnAir {
    frame: Vec<u8>,
    program_pads: Vec<(i64, i64, i64, i64, i64)>,
    tile_width: i64,
}

fn run_program(layout: &str) -> OnAir {
    let mut manager = build(&build_flow(2, 0, layout, 2, (320, 180)));
    manager.start().expect("CPU vision mixer should start");
    let sink = manager
        .pipeline()
        .by_name("pgmsink")
        .expect("appsink in pipeline")
        .downcast::<gstreamer_app::AppSink>()
        .expect("appsink type");

    // The mixer's first frames are black until the input is on air: wait for a
    // frame that is mostly picture, and take the one after it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut on_air = false;
    let frame = loop {
        assert!(
            std::time::Instant::now() < deadline,
            "{layout}: the input never appeared in PGM within 20s"
        );
        let Some(sample) = sink.try_pull_sample(gstreamer::ClockTime::from_mseconds(500)) else {
            continue;
        };
        let map = sample
            .buffer()
            .expect("buffer")
            .map_readable()
            .expect("map");
        let lit = map
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 100 || px[1] > 100 || px[2] > 100)
            .count();
        if lit * 2 > map.len() / 4 {
            if on_air {
                break map.to_vec();
            }
            on_air = true;
        }
    };

    let program_pads = ["sink_0", "sink_1"]
        .iter()
        .map(|pad| {
            let (x, y, w, h) = pad_rect(&manager, "mixer", pad);
            (x, y, w, h, pad_int(&manager, "mixer", pad, "zorder"))
        })
        .collect();
    let tile_width = pad_rect(&manager, "mv_comp", "sink_0").2;
    manager.stop().expect("stop");
    OnAir {
        frame,
        program_pads,
        tile_width,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn the_program_output_is_the_same_with_both_layouts() {
    let standard = run_program("standard");
    let fill = run_program("fill");
    assert!(
        fill.tile_width > standard.tile_width,
        "the two runs did not use different layouts"
    );
    assert_eq!(standard.program_pads, fill.program_pads);
    assert!(standard.frame == fill.frame, "PGM frames differ");
}

/// `overlay_alpha` fades the names on the pictures with their background, so
/// that at 0 each tile is the source alone (#2057).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn overlay_alpha_0_leaves_nothing_of_the_names_on_the_tiles() {
    const WIDTH: usize = 1280;
    const INPUTS: usize = 2;

    let mut flow = build_flow(INPUTS, 0, "fill", INPUTS, (320, 180));
    for e in &mut flow.elements {
        if e.element_type == "videotestsrc" {
            e.properties.insert("pattern".to_string(), text("white"));
        }
    }
    // Read the multiview instead of throwing it away.
    let multiview_out = format!("{BLOCK}:multiview_out");
    flow.links.retain(|l| l.from != multiview_out);
    flow.elements.retain(|e| e.id != "mvsink");
    flow.elements
        .push(element("mvconv", "videoconvert", vec![]));
    flow.elements.push(element(
        "mvcaps",
        "capsfilter",
        vec![("caps", text("video/x-raw,format=RGBA"))],
    ));
    flow.elements.push(element(
        "mvsink",
        "appsink",
        vec![
            ("sync", PropertyValue::Bool(false)),
            ("max-buffers", PropertyValue::UInt(1)),
            ("drop", PropertyValue::Bool(true)),
        ],
    ));
    for (from, to) in [
        (multiview_out.as_str(), "mvconv:sink"),
        ("mvconv:src", "mvcaps:sink"),
        ("mvcaps:src", "mvsink:sink"),
    ] {
        flow.links.push(strom_types::Link {
            from: from.to_string(),
            to: to.to_string(),
        });
    }

    let mut manager = build(&flow);
    manager.start().expect("CPU vision mixer should start");
    let sink = manager
        .pipeline()
        .by_name("mvsink")
        .expect("appsink in pipeline")
        .downcast::<gstreamer_app::AppSink>()
        .expect("appsink type");
    let overlay = get_overlay_state(&manager.flow_id(), BLOCK).expect("overlay state");
    let tiles: Vec<(usize, usize, usize, usize)> = overlay
        .layout
        .thumbnail_rects
        .iter()
        .map(|r| {
            let (x, y, w, h) = r.as_ints();
            (x as usize, y as usize, w as usize, h as usize)
        })
        .collect();

    let wait_for = |what: &str, done: &dyn Fn(&[u8]) -> bool| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "no multiview frame with {what} within 20s"
            );
            let Some(sample) = sink.try_pull_sample(gstreamer::ClockTime::from_mseconds(500))
            else {
                continue;
            };
            let map = sample
                .buffer()
                .expect("buffer")
                .map_readable()
                .expect("map");
            if done(&map) {
                return;
            }
        }
    };
    let rgb = |frame: &[u8], x: usize, y: usize| -> [u8; 3] {
        let at = (y * WIDTH + x) * 4;
        [frame[at], frame[at + 1], frame[at + 2]]
    };

    // With the overlay up, the source is in each tile and something dark, the
    // name's background, is across the lower third of it, inside the borders.
    wait_for("both sources and their names", &|frame: &[u8]| {
        tiles.iter().all(|&(x, y, w, h)| {
            let source_in = rgb(frame, x + w / 2, y + h / 3).iter().all(|&c| c >= 245);
            let named = (y + h - h / 3..y + h - 8).any(|py| {
                (x + w / 4..x + w * 3 / 4).any(|px| rgb(frame, px, py).iter().all(|&c| c < 150))
            });
            source_in && named
        })
    });

    manager
        .set_overlay_alpha(BLOCK, INPUTS, 0.0)
        .expect("set overlay alpha");

    wait_for("nothing but the source in the tiles", &|frame: &[u8]| {
        tiles.iter().all(|&(x, y, w, h)| {
            // Two pixels in: a subsampled blend format rounds odd positions.
            (y + 2..y + h - 2)
                .all(|py| (x + 2..x + w - 2).all(|px| rgb(frame, px, py).iter().all(|&c| c >= 245)))
        })
    });

    manager.stop().expect("stop");
}

/// CPU time the multiview compositor's thread spends per frame with three and
/// eight 1280x720 inputs, printed for both layouts. A measurement, not a check:
/// it has no bound and passes whatever the figures are.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn measure_multiview_cpu_per_frame() {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    const SKIP: usize = 15;
    const FRAMES: usize = 90;

    for (inputs, layout) in [(3, "standard"), (3, "fill"), (8, "standard"), (8, "fill")] {
        let mut manager = build(&build_flow(inputs, 0, layout, inputs, (1280, 720)));
        let compositor = manager
            .pipeline()
            .by_name(&format!("{BLOCK}:mv_comp"))
            .expect("multiview compositor");
        // Blend on the aggregating thread, so its clock sees all of the work.
        if compositor.find_property("max-threads").is_some() {
            compositor.set_property_from_str("max-threads", "1");
        }
        // Thread CPU time at each output frame, read on the thread itself.
        let times = Arc::new(Mutex::new(Vec::with_capacity(SKIP + FRAMES)));
        let seen = Arc::clone(&times);
        compositor.static_pad("src").expect("src pad").add_probe(
            gstreamer::PadProbeType::BUFFER,
            move |_, _| {
                let mut now = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                };
                // SAFETY: `now` is a valid timespec for the call to fill in.
                unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
                let mut seen = seen.lock().unwrap();
                if seen.len() < SKIP + FRAMES {
                    seen.push(now.tv_sec as f64 * 1e3 + now.tv_nsec as f64 / 1e6);
                }
                gstreamer::PadProbeReturn::Ok
            },
        );
        manager.start().expect("CPU vision mixer should start");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while times.lock().unwrap().len() < SKIP + FRAMES {
            assert!(
                std::time::Instant::now() < deadline,
                "{layout}: the multiview produced too few frames within 60s"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        manager.stop().expect("stop");

        let times = times.lock().unwrap();
        let per_frame = (times[SKIP + FRAMES - 1] - times[SKIP]) / (FRAMES - 1) as f64;
        writeln!(
            std::io::stderr(),
            "multiview CPU, {inputs} inputs, {layout}: {per_frame:.2} ms per frame"
        )
        .unwrap();
    }
}
