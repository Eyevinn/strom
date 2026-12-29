//! What the vision mixer reports about its own picture, checked on a real
//! CPU mixer flow built through `PipelineManager`: `input_media_age_ms` from
//! the state, and `actual_transition_type` from a take.

use crate::common;

use gstreamer::prelude::*;
use std::collections::HashMap;
use strom::gst::pipeline::PipelineManager;
use strom_types::vision_mixer::{PipTransforms, SourceCrop};
use strom_types::{Flow, PropertyValue as PV};

/// A take index for `trigger_transition`, which takes `usize` on main and
/// `Option<usize>` once #806 lands. Either signature accepts this.
fn idx<T: From<usize>>(i: usize) -> T {
    T::from(i)
}

fn elem(id: &str, ty: &str, props: Vec<(&str, PV)>) -> strom_types::Element {
    strom_types::Element {
        id: id.to_string(),
        element_type: ty.to_string(),
        properties: props.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    }
}

/// A CPU vision mixer with `num_inputs` inputs, of which the first `linked`
/// are fed by a live test source. Input 1, when linked, passes through a
/// valve named `valve1` so a test can stall it without EOS.
fn build_flow(block_id: &str, num_inputs: u64, linked: usize, extra: &[(&str, &str)]) -> Flow {
    let mut flow = Flow::new(format!("vm_signals_{}", block_id));
    let mut props = HashMap::new();
    props.insert(
        "compositor_preference".to_string(),
        PV::String("cpu".into()),
    );
    props.insert("num_inputs".to_string(), PV::UInt(num_inputs));
    props.insert("pgm_resolution".to_string(), PV::String("640x360".into()));
    props.insert(
        "multiview_resolution".to_string(),
        PV::String("640x360".into()),
    );
    for (k, v) in extra {
        props.insert(k.to_string(), PV::String(v.to_string()));
    }
    flow.blocks.push(strom_types::BlockInstance {
        id: block_id.to_string(),
        block_definition_id: "builtin.vision_mixer".to_string(),
        name: None,
        properties: props,
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    for block in &mut flow.blocks {
        if let Some(builder) = strom::blocks::builtin::get_builder(&block.block_definition_id) {
            block.computed_external_pads = builder.get_external_pads(&block.properties);
        }
    }
    flow.elements
        .push(elem("pgmsink", "fakesink", vec![("sync", PV::Bool(false))]));
    flow.elements
        .push(elem("mvsink", "fakesink", vec![("sync", PV::Bool(false))]));
    let mut links = vec![
        (format!("{}:pgm_out", block_id), "pgmsink:sink".to_string()),
        (
            format!("{}:multiview_out", block_id),
            "mvsink:sink".to_string(),
        ),
    ];
    for i in 0..linked {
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
                PV::String("video/x-raw,width=640,height=360,framerate=30/1".into()),
            )],
        ));
        if i == 1 {
            flow.elements.push(elem("valve1", "valve", vec![]));
            links.push(("src1:src".to_string(), "valve1:sink".to_string()));
            links.push(("valve1:src".to_string(), "caps1:sink".to_string()));
        } else {
            links.push((format!("src{}:src", i), format!("caps{}:sink", i)));
        }
        links.push((
            format!("caps{}:src", i),
            format!("{}:video_in_{}", block_id, i),
        ));
    }
    for (from, to) in links {
        flow.links.push(strom_types::Link { from, to });
    }
    flow
}

async fn start(flow: &Flow, block_id: &str) -> PipelineManager {
    gstreamer::init().unwrap();
    strom::gpu::detect_gpu_capabilities();
    let mut manager = common::manager::build(flow).expect("build pipeline");
    manager.start().expect("start pipeline");
    // A live latency answer is not proof of data: wait for the mixer to run.
    let mixer = manager
        .pipeline()
        .by_name(&format!("{}:mixer", block_id))
        .expect("mixer");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while mixer.query_position::<gstreamer::ClockTime>().is_none() {
        assert!(std::time::Instant::now() < deadline, "mixer never ran");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    manager
}

fn ages(flow: &Flow, block_id: &str) -> Vec<Option<u64>> {
    let s = strom::blocks::builtin::vision_mixer::overlay::get_overlay_state(&flow.id, block_id)
        .expect("overlay state registered");
    (0..s.num_inputs).map(|i| s.input_media_age_ms(i)).collect()
}

/// The mixer builder must install the activity probes: a live input reads
/// young, one that stalls without EOS reads old, and an unlinked one reads
/// null. Fails if the builder stops installing them, which the unit test on
/// the probe helper cannot see.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn media_age_separates_live_stalled_and_unlinked_inputs() {
    let block_id = "vmsig_age";
    let flow = build_flow(block_id, 3, 2, &[]);
    let mut manager = start(&flow, block_id).await;

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    manager
        .pipeline()
        .by_name("valve1")
        .expect("valve1")
        .set_property("drop", true);
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let a = ages(&flow, block_id);

    let _ = manager.stop();
    strom::blocks::builtin::vision_mixer::overlay::unregister_flow(&flow.id);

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

/// A punch-in (PiP 0: input 1 full frame, cropped 2x) taken to plain input 1
/// keeps the same box and animates only the crop. On air that is a zoom-out,
/// so the take must report "morph", not "fade".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn punch_in_taken_to_plain_input_reports_morph() {
    let block_id = "vmsig_punch";
    let flow = build_flow(
        block_id,
        2,
        2,
        &[
            ("num_pips", "1"),
            ("initial_pgm_source", "pip:0"),
            ("initial_pvw_source", "input:1"),
        ],
    );
    let mut manager = start(&flow, block_id).await;

    let mut crop = PipTransforms::new();
    crop.insert(
        1,
        SourceCrop {
            left: 0.25,
            top: 0.25,
            right: 0.25,
            bottom: 0.25,
        },
    );
    manager
        .apply_vision_mixer_pip_config(block_id, 0, Some(1), vec![], crop)
        .expect("pip config");

    let result = manager.trigger_transition(block_id, idx(0), idx(1), "fade", 500);

    let _ = manager.stop();
    strom::blocks::builtin::vision_mixer::overlay::unregister_flow(&flow.id);

    let (_, _, _, kind) = result.expect("take");
    assert_eq!(kind, "morph");
}

fn ftb_active(flow: &Flow, block_id: &str) -> bool {
    strom::blocks::builtin::vision_mixer::overlay::get_overlay_state(&flow.id, block_id)
        .expect("overlay state registered")
        .ftb_active
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// A take out of a PiP with a name the mixer does not know ("morph" is a
/// report, never a request) must be refused like one between plain inputs,
/// not run as a fade and reported as one. A refused take changes nothing: the
/// buses stay where they were, and a program faded to black stays marked as
/// faded, so the operator's next FTB press brings it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn unknown_transition_out_of_a_pip_is_refused() {
    let block_id = "vmsig_unknown";
    let flow = build_flow(
        block_id,
        2,
        2,
        &[
            ("num_pips", "1"),
            ("initial_pgm_source", "pip:0"),
            ("initial_pvw_source", "input:1"),
        ],
    );
    let mut manager = start(&flow, block_id).await;
    manager
        .apply_vision_mixer_pip_config(block_id, 0, Some(1), vec![], PipTransforms::new())
        .expect("pip config");
    assert!(manager.fade_to_black(block_id, 200).expect("ftb"));

    let result = manager.trigger_transition(block_id, idx(0), idx(1), "morph", 500);
    let s = strom::blocks::builtin::vision_mixer::overlay::get_overlay_state(&flow.id, block_id)
        .expect("overlay state registered");
    let (pgm_pip, pvw_input, ftb) = (s.pgm_pip(), s.pvw_input(), ftb_active(&flow, block_id));

    let _ = manager.stop();
    strom::blocks::builtin::vision_mixer::overlay::unregister_flow(&flow.id);

    let err = result.expect_err("an unknown name must be refused");
    assert!(
        err.to_string().contains("Unknown transition type: morph"),
        "unexpected error: {}",
        err
    );
    assert_eq!(pgm_pip, Some(0), "program must stay on the PiP");
    assert_eq!(pvw_input, Some(1), "preview must stay on input 1");
    assert!(ftb, "a refused take must not cancel fade-to-black");
}

/// The same refusal between plain inputs must not cancel fade-to-black either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn unknown_transition_between_inputs_keeps_fade_to_black() {
    let block_id = "vmsig_unknown_plain";
    let flow = build_flow(block_id, 2, 2, &[]);
    let mut manager = start(&flow, block_id).await;
    assert!(manager.fade_to_black(block_id, 200).expect("ftb"));

    let result = manager.trigger_transition(block_id, idx(0), idx(1), "morph", 500);
    let ftb = ftb_active(&flow, block_id);

    let _ = manager.stop();
    strom::blocks::builtin::vision_mixer::overlay::unregister_flow(&flow.id);

    assert!(result.is_err(), "an unknown name must be refused");
    assert!(ftb, "a refused take must not cancel fade-to-black");
}

/// The next event on `rx` that `pick` accepts, or `None` after 10 s.
async fn next_event(
    rx: &mut tokio::sync::broadcast::Receiver<strom_types::StromEvent>,
    pick: impl Fn(&strom_types::StromEvent) -> bool,
) -> Option<strom_types::StromEvent> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
            Ok(Ok(event)) if pick(&event) => return Some(event),
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return None,
            _ => {}
        }
    }
    None
}

/// Selecting a PiP for preview and changing a PiP's layout both go out as
/// events (issue #993), from `AppState`, so REST and MCP callers alike are
/// covered. The layout event carries the values after clamping.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn pip_preview_and_pip_config_are_broadcast() {
    use strom_types::vision_mixer::{NormRect, Zone};
    use strom_types::StromEvent;

    let block_id = "vmsig_pip_events";
    gstreamer::init().unwrap();
    common::init_static_plugins();
    strom::gpu::detect_gpu_capabilities();

    let flow = build_flow(
        block_id,
        2,
        2,
        &[
            ("num_pips", "1"),
            ("initial_pgm_source", "input:0"),
            ("initial_pvw_source", "input:1"),
        ],
    );
    let flow_id = flow.id;
    let state = common::state::new();
    let mut events = state.events().subscribe();
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");

    state
        .select_vision_mixer_pip_for_preview(&flow_id, block_id, 0)
        .await
        .expect("select pip for preview");
    let preview = next_event(&mut events, |e| match e {
        StromEvent::VisionMixerStateChanged {
            flow_id: id,
            block_id: b,
            preview_pip,
            ..
        } => *id == flow_id && b == block_id && *preview_pip == Some(0),
        _ => false,
    })
    .await;

    // A rect outside [0,1]: x is clamped up to 0, w to the room left (1.0).
    let zone = Zone {
        rect: Some(NormRect {
            x: -0.5,
            y: 0.0,
            w: 2.0,
            h: 0.5,
        }),
        capacity: None,
        sources: vec![0],
        border: None,
    };
    let mut crop = PipTransforms::new();
    crop.insert(
        0,
        SourceCrop {
            left: 0.25,
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
        },
    );
    state
        .apply_vision_mixer_pip_config(&flow_id, block_id, 0, Some(1), vec![zone], crop)
        .await
        .expect("pip config");
    let changed = next_event(&mut events, |e| match e {
        StromEvent::VisionMixerPipChanged {
            flow_id: id,
            block_id: b,
            ..
        } => *id == flow_id && b == block_id,
        _ => false,
    })
    .await;

    let _ = state.stop_flow(&flow_id).await;
    strom::blocks::builtin::vision_mixer::overlay::unregister_flow(&flow_id);

    match preview.expect("selecting a PiP for preview broadcast no VisionMixerStateChanged") {
        StromEvent::VisionMixerStateChanged {
            preview_input,
            preview_pip,
            ..
        } => {
            assert_eq!(preview_pip, Some(0));
            assert_eq!(preview_input, None, "preview is a PiP, not an input");
        }
        other => panic!("unexpected event: {:?}", other),
    }

    match changed.expect("a PiP config change broadcast no VisionMixerPipChanged") {
        StromEvent::VisionMixerPipChanged {
            pip_index,
            bg,
            zones,
            transforms,
            ..
        } => {
            assert_eq!(pip_index, 0);
            assert_eq!(bg, Some(1));
            assert_eq!(zones.len(), 1);
            assert_eq!(
                zones[0].rect,
                Some(NormRect {
                    x: 0.0,
                    y: 0.0,
                    w: 1.0,
                    h: 0.5,
                }),
                "the event must carry the clamped rect, not the one sent"
            );
            assert_eq!(zones[0].sources, vec![0]);
            assert_eq!(transforms.get(&0).map(|c| c.left), Some(0.25));
        }
        other => panic!("unexpected event: {:?}", other),
    }
}
