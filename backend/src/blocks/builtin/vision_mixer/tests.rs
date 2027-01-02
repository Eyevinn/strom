//! Unit tests for the vision mixer block.

use super::layout;
use super::properties;
use std::collections::HashMap;
use strom_types::PropertyValue;

/// The overlay timer registry, its running count and its shutdown flag are all
/// process-global, and cargo runs tests in the same process in parallel. Every
/// test that starts a real timer thread takes this first: otherwise one test's
/// `shutdown_overlay_timers` stops another's thread, and each sees a baseline
/// count that includes the other's.
static OVERLAY_TIMER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Take [`OVERLAY_TIMER_TEST_LOCK`], ignoring poisoning: a panic in one timer
/// test should fail that test, not turn every later one into a poison error.
fn overlay_timer_test_guard() -> std::sync::MutexGuard<'static, ()> {
    OVERLAY_TIMER_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn test_parse_num_inputs_default() {
    let props = HashMap::new();
    assert_eq!(properties::parse_num_inputs(&props), 4);
}

#[test]
fn test_parse_num_inputs_valid() {
    let mut props = HashMap::new();
    props.insert(
        "num_inputs".to_string(),
        PropertyValue::String("8".to_string()),
    );
    assert_eq!(properties::parse_num_inputs(&props), 8);
}

#[test]
fn test_parse_num_inputs_clamped_to_max() {
    let mut props = HashMap::new();
    props.insert(
        "num_inputs".to_string(),
        PropertyValue::String("9999".to_string()),
    );
    assert_eq!(
        properties::parse_num_inputs(&props),
        strom_types::vision_mixer::MAX_NUM_INPUTS
    );
}

#[test]
fn test_parse_num_inputs_clamped_min() {
    let mut props = HashMap::new();
    props.insert(
        "num_inputs".to_string(),
        PropertyValue::String("1".to_string()),
    );
    assert_eq!(properties::parse_num_inputs(&props), 2); // MIN
}

#[test]
fn test_parse_input_labels_defaults() {
    let props = HashMap::new();
    let labels = properties::parse_input_labels(&props, 4);
    assert_eq!(labels, vec!["In 1", "In 2", "In 3", "In 4"]);
}

#[test]
fn test_parse_input_labels_custom() {
    let mut props = HashMap::new();
    props.insert(
        "input_0_label".to_string(),
        PropertyValue::String("Camera 1".to_string()),
    );
    props.insert(
        "input_2_label".to_string(),
        PropertyValue::String("Graphics".to_string()),
    );
    let labels = properties::parse_input_labels(&props, 4);
    assert_eq!(labels[0], "Camera 1");
    assert_eq!(labels[1], "In 2"); // default
    assert_eq!(labels[2], "Graphics");
    assert_eq!(labels[3], "In 4"); // default
}

const ASPECT_16_9: f64 = 16.0 / 9.0;
const STANDARD: layout::MultiviewLayout = layout::MultiviewLayout::Standard;

#[test]
fn test_layout_compute_basic() {
    let l = layout::compute_layout(1920, 1080, 4, 0, ASPECT_16_9, false, STANDARD);
    assert_eq!(l.num_inputs, 4);
    assert_eq!(l.thumbnail_rects.len(), 4);
    assert_eq!(l.label_positions.len(), 4);
    // PVW is left, PGM is right
    assert!(l.pvw_rect.x < l.pgm_rect.x);
    // Both on same row
    assert_eq!(l.pvw_rect.y as i32, l.pgm_rect.y as i32);
    // Big rects are snapped to source aspect.
    let aspect = l.pgm_rect.w / l.pgm_rect.h;
    assert!(
        (aspect - ASPECT_16_9).abs() < 0.02,
        "PGM big rect aspect {aspect} != 16:9"
    );
    // Each thumbnail rect is also snapped to source aspect.
    for r in &l.thumbnail_rects {
        let a = r.w / r.h;
        assert!(
            (a - ASPECT_16_9).abs() < 0.02,
            "thumb aspect {a} != 16:9 for rect {r:?}"
        );
    }
}

#[test]
fn test_layout_swap_pvw_pgm() {
    let normal = layout::compute_layout(1920, 1080, 4, 0, ASPECT_16_9, false, STANDARD);
    let swapped = layout::compute_layout(1920, 1080, 4, 0, ASPECT_16_9, true, STANDARD);
    // Swap mirrors the two big rects: PGM is now on the left, PVW on the right.
    assert!(swapped.pgm_rect.x < swapped.pvw_rect.x);
    // The geometry is exactly mirrored — swapped PVW sits where PGM was.
    assert_eq!(swapped.pvw_rect.x as i32, normal.pgm_rect.x as i32);
    assert_eq!(swapped.pgm_rect.x as i32, normal.pvw_rect.x as i32);
    // Labels follow their rects, so they swap sides too.
    assert!(swapped.pgm_label_pos.x < swapped.pvw_label_pos.x);
}

#[test]
fn test_layout_compute_10_inputs() {
    // 10 slots → (5, 2) grid (cell aspect ≈ 1.43, zero empty cells beats
    // any alternative on the combined aspect+empty cost).
    let l = layout::compute_layout(1920, 1080, 10, 0, ASPECT_16_9, false, STANDARD);
    assert_eq!(l.thumbnail_rects.len(), 10);
    // First 5 in row 1, next 5 in row 2
    let row1_y = l.thumbnail_rects[0].y;
    let row2_y = l.thumbnail_rects[5].y;
    assert!(row2_y > row1_y, "Row 2 should be below row 1");
    // All in row 1 same y
    for i in 0..5 {
        assert_eq!(l.thumbnail_rects[i].y as i32, row1_y as i32);
    }
    // All in row 2 same y
    for i in 5..10 {
        assert_eq!(l.thumbnail_rects[i].y as i32, row2_y as i32);
    }
}

#[test]
fn test_layout_compute_with_pip_tile() {
    // 4 inputs + 1 PiP tile = 5 slots → (3, 2) grid: 3 in row 1, 2 in row 2.
    // PiP is slot 4 → row 1 (second row), col 1. Last input is slot 3 →
    // row 1, col 0. Same row, PiP to the right of last input.
    let l = layout::compute_layout(1920, 1080, 4, 1, ASPECT_16_9, false, STANDARD);
    assert_eq!(l.num_inputs, 4);
    assert_eq!(l.num_pips, 1);
    assert_eq!(l.thumbnail_rects.len(), 4);
    assert_eq!(l.pip_tile_rects.len(), 1);
    assert_eq!(l.pip_label_positions.len(), 1);

    let last_thumb = l.thumbnail_rects.last().unwrap();
    let pip = &l.pip_tile_rects[0];
    assert_eq!(
        pip.y as i32, last_thumb.y as i32,
        "PiP tile shares row with last input"
    );
    assert!(
        pip.x > last_thumb.x,
        "PiP tile sits to the right of last input"
    );

    // Bg pad position fills the whole tile.
    let (bx, by, bw, bh) = layout::pip_bg_pad_position(&l, 0);
    assert_eq!(bx, pip.x as i32);
    assert_eq!(by, pip.y as i32);
    assert_eq!(bw, pip.w as i32);
    assert_eq!(bh, pip.h as i32);

    // PiP tile is also snapped to source aspect.
    let a = pip.w / pip.h;
    assert!(
        (a - ASPECT_16_9).abs() < 0.02,
        "PiP tile aspect {a} != 16:9"
    );
}

#[test]
fn test_pip_overlay_rects_tile_within_bg() {
    let l = layout::compute_layout(1920, 1080, 4, 1, ASPECT_16_9, false, STANDARD);
    let (bx, by, bw, bh) = layout::pip_bg_pad_position(&l, 0);

    // Two overlays → side-by-side aspect-preserving cells within the PiP tile.
    let rects =
        strom_types::vision_mixer::compute_pip_overlay_rects(bx, by, bw, bh, 2, ASPECT_16_9);
    assert_eq!(rects.len(), 2);
    for (rx, ry, rw, rh) in &rects {
        assert!(*rx >= bx && *ry >= by);
        assert!(*rx + *rw <= bx + bw);
        assert!(*ry + *rh <= by + bh);
    }
    // Side-by-side: second rect to the right of the first, same y.
    assert!(rects[1].0 > rects[0].0);
    assert_eq!(rects[1].1, rects[0].1);
    // Each cell preserves 16:9.
    let (_, _, w, h) = rects[0];
    assert!((w as f64 / h as f64 - 16.0 / 9.0).abs() < 0.05);
}

#[test]
fn test_parse_num_pips_clamped() {
    let mut props = HashMap::new();
    props.insert(
        "num_pips".to_string(),
        PropertyValue::String("99".to_string()),
    );
    assert_eq!(
        properties::parse_num_pips(&props),
        strom_types::vision_mixer::MAX_NUM_PIPS
    );
}

#[test]
fn test_parse_initial_pgm_pvw() {
    let mut props = HashMap::new();
    props.insert("initial_pgm_input".to_string(), PropertyValue::UInt(3));
    props.insert("initial_pvw_input".to_string(), PropertyValue::UInt(1));
    assert_eq!(properties::parse_initial_pgm(&props, 4), 3);
    assert_eq!(properties::parse_initial_pvw(&props, 4), 1);
}

#[test]
fn test_parse_initial_source_falls_back_to_legacy_uint() {
    use strom_types::vision_mixer::Source;
    let mut props = HashMap::new();
    props.insert("initial_pgm_input".to_string(), PropertyValue::UInt(2));
    assert_eq!(
        properties::parse_initial_pgm_source(&props, 4, 0),
        Source::Input(2),
        "missing initial_pgm_source falls back to UInt initial_pgm_input"
    );
}

#[test]
fn test_parse_initial_source_string_input() {
    use strom_types::vision_mixer::Source;
    let mut props = HashMap::new();
    props.insert(
        "initial_pgm_source".to_string(),
        PropertyValue::String("input:1".to_string()),
    );
    assert_eq!(
        properties::parse_initial_pgm_source(&props, 4, 1),
        Source::Input(1)
    );
}

#[test]
fn test_parse_initial_source_string_pip() {
    use strom_types::vision_mixer::Source;
    let mut props = HashMap::new();
    props.insert(
        "initial_pgm_source".to_string(),
        PropertyValue::String("pip:0".to_string()),
    );
    assert_eq!(
        properties::parse_initial_pgm_source(&props, 4, 1),
        Source::Pip(0)
    );
}

#[test]
fn test_parse_initial_source_pip_index_out_of_range_falls_back() {
    use strom_types::vision_mixer::Source;
    let mut props = HashMap::new();
    props.insert(
        "initial_pgm_source".to_string(),
        PropertyValue::String("pip:5".to_string()),
    );
    // Only 1 PiP exists → pip:5 is invalid → fall back to first input.
    assert_eq!(
        properties::parse_initial_pgm_source(&props, 4, 1),
        Source::Input(0)
    );
}

#[test]
fn test_parse_initial_pgm_clamped() {
    let mut props = HashMap::new();
    props.insert("initial_pgm_input".to_string(), PropertyValue::UInt(99));
    assert_eq!(properties::parse_initial_pgm(&props, 4), 3); // max index = 3
}

/// `overlay_states` and `overlay_renderers` share the same lifecycle: they are
/// populated together in `build_overlay` and must be cleared together by
/// `unregister_flow`, which `state.rs::teardown_flow` calls on every teardown
/// path. If you add another per-block registry in this module, clear it in
/// `unregister_flow` too and extend this test.
///
/// Two flows are registered so the sweep is checked for aim as well as reach:
/// clearing one flow must not touch another flow's overlay.
#[test]
fn overlay_registries_round_trip() {
    use super::overlay::{
        get_overlay_renderer, get_overlay_state, register_overlay_renderer, register_overlay_state,
        unregister_flow, OverlayRenderer, VisionMixerOverlayState,
    };
    use gstreamer as gst;
    use gstreamer_app as gst_app;
    use std::sync::{Arc, Mutex};

    gst::init().unwrap();

    let flow_id = strom_types::FlowId::new_v4();
    let other_flow_id = strom_types::FlowId::new_v4();
    let block_id = "test-vm-overlay-cleanup-block-id";
    let other_block_id = "test-vm-overlay-cleanup-other-flow-block-id";

    let lo = layout::compute_layout(1280, 720, 4, 0, ASPECT_16_9, false, STANDARD);
    let state = Arc::new(VisionMixerOverlayState::new(
        4,
        0,
        0,
        1,
        vec!["A".into(), "B".into(), "C".into(), "D".into()],
        lo,
        1920,
        1080,
        false,
        super::overlay::PipInitialState::default(),
    ));

    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", 1280i32)
        .field("height", 720i32)
        .field("framerate", gst::Fraction::new(50, 1))
        .build();
    let appsrc = gst_app::AppSrc::builder().caps(&caps).build();

    let renderer = Arc::new(Mutex::new(OverlayRenderer::new(
        appsrc,
        caps,
        Arc::clone(&state),
        1280,
        720,
    )));

    register_overlay_state(flow_id, block_id, Arc::clone(&state));
    register_overlay_renderer(flow_id, block_id, Arc::clone(&renderer));
    register_overlay_state(other_flow_id, other_block_id, Arc::clone(&state));
    register_overlay_renderer(other_flow_id, other_block_id, Arc::clone(&renderer));

    assert!(
        get_overlay_state(&flow_id, block_id).is_some(),
        "state should be registered"
    );
    assert!(
        get_overlay_renderer(&flow_id, block_id).is_some(),
        "renderer should be registered"
    );

    unregister_flow(&flow_id);

    assert!(
        get_overlay_state(&flow_id, block_id).is_none(),
        "state must be cleaned (otherwise API still sees stale block)"
    );
    assert!(
        get_overlay_renderer(&flow_id, block_id).is_none(),
        "renderer must be cleaned (otherwise overlay-timer-* thread leaks)"
    );
    assert!(
        get_overlay_state(&other_flow_id, other_block_id).is_some()
            && get_overlay_renderer(&other_flow_id, other_block_id).is_some(),
        "tearing down one flow must not clear another flow's overlay"
    );

    unregister_flow(&other_flow_id);
}

/// `shutdown_overlay_timers` must wait until the timer thread has left cairo,
/// not just signal it: a thread still painting while `exit()` frees pixman's
/// globals is the `overlay-timer-*` SIGSEGV on graceful shutdown.
#[test]
fn shutdown_overlay_timers_joins_running_timer() {
    use super::overlay::{
        overlay_timers_running, register_overlay_renderer, register_overlay_state,
        shutdown_overlay_timers, start_overlay_timer, unregister_flow, OverlayRenderer,
        VisionMixerOverlayState,
    };
    use gstreamer as gst;
    use gstreamer::prelude::{ElementExt, GstBinExt};
    use gstreamer_app as gst_app;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let _serialized = overlay_timer_test_guard();
    gst::init().unwrap();

    let flow_id = strom_types::FlowId::new_v4();
    let block_id = "test-vm-overlay-timer-shutdown-block-id";

    let lo = layout::compute_layout(1280, 720, 4, 0, ASPECT_16_9, false, STANDARD);
    let state = Arc::new(VisionMixerOverlayState::new(
        4,
        0,
        0,
        1,
        vec!["A".into(), "B".into(), "C".into(), "D".into()],
        lo,
        1920,
        1080,
        false,
        super::overlay::PipInitialState::default(),
    ));

    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", 1280i32)
        .field("height", 720i32)
        .field("framerate", gst::Fraction::new(50, 1))
        .build();
    // Mirror production: leaky and non-blocking, so a render in flight cannot
    // stall the join.
    let appsrc = gst_app::AppSrc::builder()
        .caps(&caps)
        .format(gst::Format::Time)
        .is_live(false)
        .do_timestamp(true)
        .max_buffers(2)
        .leaky_type(gst_app::AppLeakyType::Upstream)
        .build();
    // Parented like production: the timer treats an appsrc with no parent as a
    // torn-down pipeline and exits, so a bare appsrc would never reach cairo.
    // The bin stays NULL, leaving the appsrc's own state to the line below.
    let bin = gst::Bin::new();
    bin.add(&appsrc).expect("appsrc should add to bin");
    // The timer only enters its render loop once the appsrc reports PLAYING.
    appsrc
        .set_state(gst::State::Playing)
        .expect("appsrc should reach PLAYING");

    let renderer = Arc::new(Mutex::new(OverlayRenderer::new(
        appsrc.clone(),
        caps,
        Arc::clone(&state),
        1280,
        720,
    )));

    register_overlay_state(flow_id, block_id, Arc::clone(&state));
    register_overlay_renderer(flow_id, block_id, Arc::clone(&renderer));

    let before = overlay_timers_running();
    start_overlay_timer(
        flow_id,
        block_id.to_string(),
        Arc::clone(&renderer),
        (50, 1),
    );

    // Wait for a real render, so shutdown interrupts a thread inside cairo
    // rather than one waiting for PLAYING.
    let deadline = Instant::now() + Duration::from_secs(10);
    while appsrc.current_level_buffers() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        appsrc.current_level_buffers() > 0,
        "overlay timer should have rendered and pushed a frame before shutdown"
    );

    shutdown_overlay_timers();

    // No sleep, no retry: the thread must be gone once the call returns.
    assert_eq!(
        overlay_timers_running(),
        before,
        "shutdown_overlay_timers must join the timer thread, not just signal it"
    );

    let _ = appsrc.set_state(gst::State::Null);
    drop(bin);
    unregister_flow(&flow_id);
    // The flag is process-global and terminal; clear it for later tests.
    super::overlay::reset_overlay_timers_shutdown_for_test();
}

/// The timer's backstop: a teardown path that never unregisters the renderer
/// must still cost only a thread exit, not a core burning for the life of the
/// process. The registry is deliberately left populated here — the only signal
/// the thread gets is its appsrc losing its parent, which is what a finalizing
/// pipeline does to its children.
#[test]
fn overlay_timer_exits_when_its_appsrc_is_orphaned() {
    use super::overlay::{
        overlay_timers_running, register_overlay_renderer, register_overlay_state,
        start_overlay_timer, unregister_flow, OverlayRenderer, VisionMixerOverlayState,
    };
    use gstreamer as gst;
    use gstreamer::prelude::{ElementExt, GstBinExt};
    use gstreamer_app as gst_app;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let _serialized = overlay_timer_test_guard();
    gst::init().unwrap();

    let flow_id = strom_types::FlowId::new_v4();
    let block_id = "test-vm-overlay-timer-orphan-block-id";

    let lo = layout::compute_layout(1280, 720, 4, 0, ASPECT_16_9, false, STANDARD);
    let state = Arc::new(VisionMixerOverlayState::new(
        4,
        0,
        0,
        1,
        vec!["A".into(), "B".into(), "C".into(), "D".into()],
        lo,
        1920,
        1080,
        false,
        super::overlay::PipInitialState::default(),
    ));

    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", 1280i32)
        .field("height", 720i32)
        .field("framerate", gst::Fraction::new(50, 1))
        .build();
    let appsrc = gst_app::AppSrc::builder()
        .caps(&caps)
        .format(gst::Format::Time)
        .is_live(false)
        .do_timestamp(true)
        .max_buffers(2)
        .leaky_type(gst_app::AppLeakyType::Upstream)
        .build();
    let bin = gst::Bin::new();
    bin.add(&appsrc).expect("appsrc should add to bin");
    appsrc
        .set_state(gst::State::Playing)
        .expect("appsrc should reach PLAYING");

    let renderer = Arc::new(Mutex::new(OverlayRenderer::new(
        appsrc.clone(),
        caps,
        Arc::clone(&state),
        1280,
        720,
    )));

    register_overlay_state(flow_id, block_id, Arc::clone(&state));
    register_overlay_renderer(flow_id, block_id, Arc::clone(&renderer));

    let before = overlay_timers_running();
    start_overlay_timer(
        flow_id,
        block_id.to_string(),
        Arc::clone(&renderer),
        (50, 1),
    );

    // Let it reach the push loop first, so the exit is the backstop firing and
    // not the thread still waiting for PLAYING.
    let deadline = Instant::now() + Duration::from_secs(10);
    while appsrc.current_level_buffers() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        appsrc.current_level_buffers() > 0,
        "overlay timer should be in its push loop before the appsrc is orphaned"
    );

    // What a finalizing pipeline does to its children — but with the renderer
    // still registered, as a missed unregistration would leave it.
    bin.remove(&appsrc).expect("appsrc should leave the bin");

    let deadline = Instant::now() + Duration::from_secs(5);
    while overlay_timers_running() > before && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        overlay_timers_running(),
        before,
        "an orphaned appsrc must stop the timer even with the renderer still registered"
    );

    let _ = appsrc.set_state(gst::State::Null);
    unregister_flow(&flow_id);
}

/// With `output_format` Auto, every CPU input's tee feeds branches that run
/// through `videocrop`. The input must be held to formats `videocrop` takes:
/// left open it can settle on one only the compositors accept (A444_16LE on
/// GStreamer 1.26), and the dist and PVW branches then fail with
/// not-negotiated, leaving PGM black.
#[test]
fn test_cpu_auto_format_inputs_are_held_to_videocrop_formats() {
    use crate::blocks::{builtin::get_builder, BlockBuildContext};
    use gstreamer as gst;
    use gstreamer::prelude::*;

    gst::init().unwrap();
    crate::gpu::detect_gpu_capabilities();

    let mut props = HashMap::new();
    props.insert(
        "compositor_preference".to_string(),
        PropertyValue::String("cpu".to_string()),
    );
    props.insert("num_inputs".to_string(), PropertyValue::UInt(2));
    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let built = get_builder("builtin.vision_mixer")
        .expect("vision mixer has a builder")
        .build("vm", &props, &ctx)
        .expect("CPU vision mixer builds");

    let a444: gst::Caps = "video/x-raw,format=A444_16LE".parse().unwrap();

    for i in 0..2 {
        let id = format!("vm:capsfilter_in_{}", i);
        let (_, capsfilter) = built
            .elements
            .iter()
            .find(|(eid, _)| *eid == id)
            .unwrap_or_else(|| panic!("{} is missing: input {} goes to its tee unfiltered", id, i));
        let caps = capsfilter.property::<gst::Caps>("caps");
        assert!(
            !caps.can_intersect(&a444),
            "{} lets A444_16LE through: {}",
            id,
            caps
        );
    }
}

/// The PGM compositor runs before any source publishes, drawing background.
/// A source's first frame must not move its output back to 0: the frame
/// stamped 0 reaches the encoder and every WHEP viewer of program.
#[test]
fn dist_compositor_late_first_input_does_not_rewind() {
    use super::elements::{make_dist_compositor, CompositorBackend};
    use crate::gst::aggregator_start::test_support::*;
    use gstreamer as gst;

    gst::init().unwrap();
    let mixer = make_dist_compositor(CompositorBackend::Software, 100, 30).unwrap();
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "I420")
        .field("width", 64i32)
        .field("height", 64i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .build();
    // One 64x64 I420 frame
    let (pushed, pts) = output_pts_around_late_first_input(
        &mixer,
        &caps,
        64 * 64 * 3 / 2,
        gst::ClockTime::from_nseconds(33_333_333),
        std::time::Duration::from_millis(500),
    );
    assert_no_rewind(pushed, &pts);
}

/// A flow feeds a vision mixer audio input from a tee whose other branch goes
/// to a clock-synced sink. With a source that pushes in PAUSED (a file, a
/// non-live test source), the tee pushes the first buffer into each branch in
/// turn. The metering branch must take it without holding the thread, or the
/// other branch never gets a buffer, its sink never prerolls, and the flow
/// never reaches PLAYING. It must still meter.
#[test]
fn audio_meter_does_not_hold_the_upstream_thread_in_preroll() {
    use crate::blocks::{builtin::get_builder, BlockBuildContext};
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use std::collections::{HashSet, VecDeque};
    use strom_types::MediaType;

    gst::init().unwrap();
    crate::gpu::detect_gpu_capabilities();

    let mut props = HashMap::new();
    props.insert(
        "compositor_preference".to_string(),
        PropertyValue::String("cpu".to_string()),
    );
    props.insert("num_inputs".to_string(), PropertyValue::UInt(2));
    let builder = get_builder("builtin.vision_mixer").expect("vision mixer has a builder");
    let pads = builder.get_external_pads(&props).expect("external pads");
    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let built = builder
        .build("vm", &props, &ctx)
        .expect("CPU vision mixer builds");

    // Only the metering chains run: everything reachable from the audio
    // inputs through the block's own links.
    let audio_inputs: Vec<_> = pads
        .inputs
        .iter()
        .filter(|p| p.media_type == MediaType::Audio)
        .collect();
    assert!(audio_inputs.len() >= 2, "per-input audio plus PGM audio");
    let mut chain: HashSet<String> = HashSet::new();
    let mut todo: VecDeque<String> = audio_inputs
        .iter()
        .map(|p| format!("vm:{}", p.internal_element_id))
        .collect();
    while let Some(id) = todo.pop_front() {
        if chain.insert(id.clone()) {
            for (from, to) in &built.internal_links {
                if from.element_id == id {
                    todo.push_back(to.element_id.clone());
                }
            }
        }
    }
    let pipeline = gst::Pipeline::new();
    let element = |id: &str| {
        built
            .elements
            .iter()
            .find(|(eid, _)| eid == id)
            .map(|(_, e)| e.clone())
            .unwrap_or_else(|| panic!("builder produced no element {id}"))
    };
    for id in &chain {
        pipeline.add(&element(id)).unwrap();
    }
    // No queue (a thread per meter) and no sink (it would preroll) in the
    // chain, and the chain ends at the level, whose probe drops every buffer.
    // An identity there drops by `rand()`, and can let a buffer through to
    // its unlinked src pad.
    for id in &chain {
        let e = element(id);
        let type_name = e.type_().name();
        assert_ne!(type_name, "GstQueue", "{id} adds a thread per meter");
        assert!(
            !e.element_flags().contains(gst::ElementFlags::SINK),
            "{id} is a sink: it would preroll in the upstream thread"
        );
        for pad in e.src_pads() {
            let linked_inside = built
                .internal_links
                .iter()
                .any(|(from, _)| from.element_id == *id);
            if !linked_inside {
                assert_eq!(
                    type_name,
                    "GstLevel",
                    "{id} ({type_name}) ends the meter chain with {} unlinked",
                    pad.name()
                );
            }
        }
    }
    for (from, to) in &built.internal_links {
        if chain.contains(&from.element_id) {
            let src = element(&from.element_id);
            let dst = element(&to.element_id);
            src.link_pads(from.pad_name.as_deref(), &dst, to.pad_name.as_deref())
                .unwrap_or_else(|e| panic!("link {from:?} -> {to:?}: {e}"));
        }
    }

    for input in &audio_inputs {
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", false)
            .build()
            .unwrap();
        let tee = gst::ElementFactory::make("tee").build().unwrap();
        let queue = gst::ElementFactory::make("queue").build().unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", true)
            .build()
            .unwrap();
        pipeline.add_many([&src, &tee, &queue, &sink]).unwrap();
        src.link(&tee).unwrap();
        // The metering branch first, so the tee pushes into it first.
        tee.request_pad_simple("src_%u")
            .unwrap()
            .link(
                &element(&format!("vm:{}", input.internal_element_id))
                    .static_pad(&input.internal_pad_name)
                    .unwrap(),
            )
            .expect("audio input links");
        gst::Element::link_many([&tee, &queue, &sink]).unwrap();
    }

    let result = pipeline.set_state(gst::State::Playing);
    let (reached, state, _) = pipeline.state(gst::ClockTime::from_seconds(5));
    let _ = pipeline.set_state(gst::State::Null);
    assert!(
        result.is_ok() && reached.is_ok() && state == gst::State::Playing,
        "the flow did not reach PLAYING ({reached:?}, {state:?}): the metering \
         branch held the upstream thread in preroll"
    );

    // Run again and wait for every meter to report.
    pipeline.set_state(gst::State::Playing).unwrap();
    let bus = pipeline.bus().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut metered = HashSet::new();
    while metered.len() < audio_inputs.len() {
        assert!(
            std::time::Instant::now() < deadline,
            "meters reported: {metered:?}"
        );
        let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::from_mseconds(50),
            &[gst::MessageType::Element, gst::MessageType::Error],
        ) else {
            continue;
        };
        if let gst::MessageView::Error(err) = msg.view() {
            panic!("pipeline error: {err:?}");
        }
        if msg
            .structure()
            .map(|s| s.name() == "level")
            .unwrap_or(false)
        {
            metered.insert(msg.src().unwrap().name().to_string());
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
}

/// Overlay state with four inputs labelled A-D, for the live label tests.
fn four_input_overlay_state() -> std::sync::Arc<super::overlay::VisionMixerOverlayState> {
    let lo = layout::compute_layout(1280, 720, 4, 0, ASPECT_16_9, false, STANDARD);
    std::sync::Arc::new(super::overlay::VisionMixerOverlayState::new(
        4,
        0,
        0,
        1,
        vec!["A".into(), "B".into(), "C".into(), "D".into()],
        lo,
        1920,
        1080,
        false,
        super::overlay::PipInitialState::default(),
    ))
}

/// A label changed on a running mixer has to reach the multiview on the next
/// tick, not wait for something else (a take, the clock) to redraw it. The
/// renderer only redraws on a state change, so the label has to count as one.
#[test]
fn live_label_change_redraws_the_multiview() {
    use super::overlay::OverlayRenderer;
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use gstreamer_app as gst_app;
    use std::time::{Duration, SystemTime};

    gst::init().unwrap();

    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", 1280i32)
        .field("height", 720i32)
        .field("framerate", gst::Fraction::new(50, 1))
        .build();
    let now_secs = || {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };

    // The overlay clock also redraws once a second. A run that crosses a
    // second boundary cannot tell the two apart, so it is retried.
    for _attempt in 0..3 {
        let state = four_input_overlay_state();
        let appsrc = gst_app::AppSrc::builder()
            .caps(&caps)
            .format(gst::Format::Time)
            .do_timestamp(true)
            .max_buffers(2)
            .build();
        let appsink = gst_app::AppSink::builder().sync(false).build();
        let pipeline = gst::Pipeline::new();
        pipeline
            .add_many([appsrc.upcast_ref::<gst::Element>(), appsink.upcast_ref()])
            .unwrap();
        appsrc.link(&appsink).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        let mut renderer =
            OverlayRenderer::new(appsrc.clone(), caps.clone(), state.clone(), 1280, 720);
        let pull = || appsink.try_pull_sample(gst::ClockTime::from_mseconds(500));

        let started = now_secs();
        assert!(renderer.render_if_dirty(), "first render should push");
        let first = pull().expect("first frame");

        // Nothing changed: no new frame.
        renderer.render_if_dirty();
        let idle = appsink.try_pull_sample(gst::ClockTime::from_mseconds(100));

        let flow_id = strom_types::FlowId::new_v4();
        let block_id = "test-vm-live-label-redraw-block-id";
        super::overlay::register_overlay_state(flow_id, block_id, state.clone());
        let applied = super::apply_live_label(
            &flow_id,
            block_id,
            "input_2_label",
            &PropertyValue::String("Guest".into()),
        );
        super::overlay::unregister_flow(&flow_id);
        applied.expect("label should apply to the registered mixer");
        renderer.render_if_dirty();
        let relabelled = pull();
        let crossed_second = now_secs() != started;

        pipeline.set_state(gst::State::Null).unwrap();
        if crossed_second {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        assert!(idle.is_none(), "an unchanged overlay must not redraw");
        let relabelled = relabelled.expect("a label change must redraw the multiview");
        let bytes = |s: &gst::Sample| s.buffer().unwrap().map_readable().unwrap().to_vec();
        assert_ne!(
            bytes(&first),
            bytes(&relabelled),
            "the redrawn frame should show the new label"
        );
        return;
    }
    panic!("every attempt crossed a second boundary");
}

/// `input_N_label` maps to `_block`, which the live property path otherwise
/// refuses as having no element to write. A label change on a running mixer
/// has to be accepted, reach the overlay, and be stored with the flow so it
/// survives a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_label_update_reaches_the_overlay_and_is_stored() {
    use super::overlay::{register_overlay_state, unregister_flow};
    use crate::state::AppState;
    use strom_types::block::{BlockInstance, Position};

    gstreamer::init().unwrap();
    let storage_file = tempfile::NamedTempFile::new().unwrap();
    let blocks_file = tempfile::NamedTempFile::new().unwrap();
    let app = AppState::new(
        crate::storage::JsonFileStorage::new(storage_file.path()),
        blocks_file.path(),
        std::env::temp_dir(),
        vec![],
        "all".to_string(),
        vec![],
        false,
        false,
    );

    let block_id = "test-vm-live-label-block-id";
    let mut flow = strom_types::Flow::new("vision-mixer-live-label-test");
    flow.blocks.push(BlockInstance {
        id: block_id.to_string(),
        block_definition_id: super::BLOCK_ID.to_string(),
        name: None,
        properties: HashMap::from([("num_inputs".to_string(), PropertyValue::UInt(4))]),
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    let flow_id = flow.id;
    app.upsert_flow(flow).await.expect("upsert_flow");

    // Stands in for the running mixer's build, which registers its overlay.
    let state = four_input_overlay_state();
    register_overlay_state(flow_id, block_id, state.clone());

    let (_, rejected) = app
        .update_block_properties(
            &flow_id,
            block_id,
            HashMap::from([
                (
                    "input_1_label".to_string(),
                    PropertyValue::String("Guest: Alex".to_string()),
                ),
                (
                    "input_3_label".to_string(),
                    PropertyValue::String(String::new()),
                ),
                (
                    "input_7_label".to_string(),
                    PropertyValue::String("Beyond".to_string()),
                ),
            ]),
            None,
            None,
        )
        .await
        .expect("update_block_properties");
    unregister_flow(&flow_id);

    assert_eq!(
        rejected.keys().collect::<Vec<_>>(),
        vec!["input_7_label"],
        "only the label beyond num_inputs should be refused: {rejected:?}"
    );
    assert_eq!(state.labels(), vec!["A", "Guest: Alex", "C", "In 4"]);

    let stored = app.get_flow(&flow_id).await.expect("flow");
    let block = stored.blocks.iter().find(|b| b.id == block_id).unwrap();
    assert!(matches!(
        block.properties.get("input_1_label"),
        Some(PropertyValue::String(s)) if s == "Guest: Alex"
    ));
    assert!(!block.properties.contains_key("input_7_label"));
}

/// Block ids are only unique within a flow. Flows built through the API can
/// give their mixers the same id (`mixer`), and two such flows can run at
/// once. Each must find its own overlay: otherwise a take, a PiP change or a
/// label meant for one flow lands on the other, and the second registration
/// stops the first flow's overlay timer (its ownership check no longer finds
/// its own renderer), freezing that multiview.
#[test]
fn flows_sharing_a_block_id_keep_their_own_overlay() {
    use super::overlay::{
        get_overlay_renderer, get_overlay_state, register_overlay_renderer, register_overlay_state,
        unregister_flow, OverlayRenderer,
    };
    use gstreamer as gst;
    use gstreamer_app as gst_app;
    use std::sync::{Arc, Mutex};

    gst::init().unwrap();

    let block_id = "mixer";
    let caps = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("width", 1280i32)
        .field("height", 720i32)
        .field("framerate", gst::Fraction::new(50, 1))
        .build();
    let register = |flow_id| {
        let state = four_input_overlay_state();
        let appsrc = gst_app::AppSrc::builder().caps(&caps).build();
        let renderer = Arc::new(Mutex::new(OverlayRenderer::new(
            appsrc,
            caps.clone(),
            Arc::clone(&state),
            1280,
            720,
        )));
        register_overlay_state(flow_id, block_id, Arc::clone(&state));
        register_overlay_renderer(flow_id, block_id, Arc::clone(&renderer));
        (state, renderer)
    };

    let flow_a = strom_types::FlowId::new_v4();
    let flow_b = strom_types::FlowId::new_v4();
    let (state_a, renderer_a) = register(flow_a);
    let (state_b, renderer_b) = register(flow_b);

    let found = |flow_id| {
        (
            get_overlay_state(&flow_id, block_id).expect("state registered"),
            get_overlay_renderer(&flow_id, block_id).expect("renderer registered"),
        )
    };
    let (found_state, found_renderer) = found(flow_a);
    assert!(
        Arc::ptr_eq(&found_state, &state_a) && Arc::ptr_eq(&found_renderer, &renderer_a),
        "flow A must still find its own overlay after flow B registered the same block id"
    );
    let (found_state, found_renderer) = found(flow_b);
    assert!(Arc::ptr_eq(&found_state, &state_b) && Arc::ptr_eq(&found_renderer, &renderer_b));

    unregister_flow(&flow_a);
    assert!(get_overlay_state(&flow_a, block_id).is_none());
    let (found_state, _) = found(flow_b);
    assert!(
        Arc::ptr_eq(&found_state, &state_b),
        "tearing down flow A must leave flow B's overlay registered"
    );
    unregister_flow(&flow_b);
}

/// An input that has never delivered a buffer reads as `None`; once it has,
/// the age is measured from that buffer and keeps growing while the input
/// stays silent. This is what separates a frozen participant from a
/// motionless one, which the picture alone cannot do.
#[test]
fn input_media_age_tracks_buffer_arrival() {
    use super::layout;
    use super::overlay::VisionMixerOverlayState;

    let lo = layout::compute_layout(1280, 720, 3, 0, ASPECT_16_9, false, STANDARD);
    let state = VisionMixerOverlayState::new(
        3,
        0,
        0,
        1,
        vec!["A".into(), "B".into(), "C".into()],
        lo,
        1920,
        1080,
        false,
        super::overlay::PipInitialState::default(),
    );

    // Nothing has arrived yet on any input.
    for i in 0..3 {
        assert_eq!(state.input_media_age_ms(i), None, "input {}", i);
    }

    state.note_input_buffer(1);
    let age = state
        .input_media_age_ms(1)
        .expect("input 1 has delivered a buffer");
    assert!(age < 1000, "fresh buffer should read as young, got {}", age);

    // Its silent neighbours are still untouched.
    assert_eq!(state.input_media_age_ms(0), None);
    assert_eq!(state.input_media_age_ms(2), None);

    // The age grows while the input stays silent.
    std::thread::sleep(std::time::Duration::from_millis(30));
    let later = state
        .input_media_age_ms(1)
        .expect("input 1 has delivered a buffer");
    assert!(
        later >= age + 20,
        "age should grow while silent: {} -> {}",
        age,
        later
    );

    // A fresh buffer resets it.
    state.note_input_buffer(1);
    assert!(state.input_media_age_ms(1).unwrap() < later);

    // Out-of-range inputs have no slot rather than panicking.
    assert_eq!(state.input_media_age_ms(9), None);
    state.note_input_buffer(9);
}

/// The activity probes must land on the dist compositor's input sink pads and
/// stamp real buffers. Exercised against a running compositor, because the
/// accessor test alone would still pass if the probes were never installed or
/// were attached to the wrong pad names.
#[test]
fn activity_probes_stamp_buffers_from_a_running_compositor() {
    use super::layout;
    use super::overlay::VisionMixerOverlayState;
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use std::sync::Arc;

    gst::init().unwrap();

    let lo = layout::compute_layout(1280, 720, 2, 0, ASPECT_16_9, false, STANDARD);
    let state = Arc::new(VisionMixerOverlayState::new(
        2,
        0,
        0,
        1,
        vec!["A".into(), "B".into()],
        lo,
        1280,
        720,
        false,
        super::overlay::PipInitialState::default(),
    ));

    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("videotestsrc")
        .property("num-buffers", 5i32)
        .build()
        .expect("videotestsrc is in gst-plugins-base");
    let comp = gst::ElementFactory::make("compositor")
        .build()
        .expect("compositor is in gst-plugins-base");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .unwrap();
    pipeline.add_many([&src, &comp, &sink]).unwrap();
    gst::Element::link_many([&comp, &sink]).unwrap();

    // sink_0 carries input 0, and must exist before the probe is installed.
    let sink_pad = comp.request_pad_simple("sink_0").expect("sink_0");
    src.static_pad("src").unwrap().link(&sink_pad).unwrap();

    super::activity::install_input_activity_probes("test-vm-activity", &comp, &state, 2);

    // Input 0 has not delivered anything until the pipeline runs.
    assert_eq!(state.input_media_age_ms(0), None);

    pipeline.set_state(gst::State::Playing).unwrap();
    let bus = pipeline.bus().unwrap();
    let _ = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(10),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    pipeline.set_state(gst::State::Null).unwrap();

    assert!(
        state.input_media_age_ms(0).is_some(),
        "input 0 delivered buffers, so its age must be stamped"
    );
    // Input 1 was never linked, so it stays unstamped.
    assert_eq!(state.input_media_age_ms(1), None);
}

/// The multiview only shows the inputs: when it falls behind (a busy CPU
/// scaling every input for its tiles), it must drop its own frames, not
/// hold up the inputs' tees and with them program. Here the multiview
/// output stops for good; program's input pads must keep getting frames.
/// Seen as a program that stayed black after a source came back, while
/// the multiview compositor scaled on a starved CPU.
#[test]
fn a_stalled_multiview_does_not_hold_up_program() {
    use crate::blocks::{builtin::get_builder, BlockBuildContext};
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use strom_types::MediaType;

    gst::init().unwrap();
    crate::gpu::detect_gpu_capabilities();

    let mut props = HashMap::new();
    for (k, v) in [
        ("compositor_preference", PropertyValue::String("cpu".into())),
        ("num_inputs", PropertyValue::UInt(2)),
        ("pgm_resolution", PropertyValue::String("320x180".into())),
        (
            "multiview_resolution",
            PropertyValue::String("320x180".into()),
        ),
    ] {
        props.insert(k.to_string(), v);
    }
    let builder = get_builder("builtin.vision_mixer").expect("vision mixer has a builder");
    let pads = builder.get_external_pads(&props).expect("external pads");
    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let built = builder
        .build("vm", &props, &ctx)
        .expect("CPU vision mixer builds");

    let pipeline = gst::Pipeline::new();
    let element = |id: &str| {
        built
            .elements
            .iter()
            .find(|(eid, _)| eid == id)
            .map(|(_, e)| e.clone())
            .unwrap_or_else(|| panic!("builder produced no element {id}"))
    };
    for (_, e) in &built.elements {
        pipeline.add(e).unwrap();
    }
    for (from, to) in &built.internal_links {
        element(&from.element_id)
            .link_pads(
                from.pad_name.as_deref(),
                &element(&to.element_id),
                to.pad_name.as_deref(),
            )
            .unwrap_or_else(|e| panic!("link {from:?} -> {to:?}: {e}"));
    }

    // Live video into every video input; the rest stays unlinked.
    for input in pads
        .inputs
        .iter()
        .filter(|p| p.media_type == MediaType::Video && p.name.starts_with("video_in_"))
    {
        let src = gst::parse::bin_from_description(
            "videotestsrc is-live=true ! \
             capsfilter caps=video/x-raw,width=320,height=180,framerate=30/1",
            true,
        )
        .unwrap();
        pipeline.add(&src).unwrap();
        src.static_pad("src")
            .unwrap()
            .link(
                &element(&format!("vm:{}", input.internal_element_id))
                    .static_pad(&input.internal_pad_name)
                    .unwrap(),
            )
            .expect("video input links");
    }

    // Program runs freely; the multiview output stops taking frames once
    // everything runs.
    let mut multiview = None;
    for output in &pads.outputs {
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add(&sink).unwrap();
        let sink_pad = sink.static_pad("sink").unwrap();
        element(&format!("vm:{}", output.internal_element_id))
            .static_pad(&output.internal_pad_name)
            .unwrap()
            .link(&sink_pad)
            .expect("output links");
        if output.name == "multiview_out" {
            multiview = Some(sink_pad);
        }
    }

    // Frames reaching program's compositor from input 0.
    let reached = Arc::new(AtomicU64::new(0));
    let counter = reached.clone();
    element("vm:mixer")
        .static_pad("sink_0")
        .expect("program pad of input 0")
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });

    pipeline.set_state(gst::State::Playing).unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        reached.load(Ordering::Relaxed) > 0,
        "program got no frame of input 0 before the multiview stalled"
    );
    multiview.expect("a multiview output").add_probe(
        gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
        |_, _| gst::PadProbeReturn::Ok,
    );
    // Long enough for every queue in front of the multiview to fill up.
    std::thread::sleep(Duration::from_secs(3));
    let before = reached.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(2));
    let after = reached.load(Ordering::Relaxed);
    pipeline.set_state(gst::State::Null).unwrap();

    // 2 s at 30 fps is 60 frames; half of that leaves room for a busy runner.
    assert!(
        after - before >= 30,
        "program got {} frames of input 0 in 2 s with the multiview stalled",
        after - before
    );
}
