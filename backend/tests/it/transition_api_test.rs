//! The transition endpoint's `from_input`/`to_input` rule: a block with no
//! PGM/PVW state requires both, a vision mixer ignores them and reports the
//! pair it took between (#806).

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gstreamer as gst;
use serde_json::{json, Value};
use std::collections::HashMap;
use strom::state::AppState;
use strom_types::{Flow, FlowId, PropertyValue as PV, StromEvent};
use tokio::sync::broadcast;
use tower::ServiceExt;

const ELEMENTS: &[&str] = &["compositor", "videotestsrc", "videoconvert", "fakesink"];
const BLOCK: &str = "mix";

/// Two live sources into a two-input CPU mixer block, its program in a fakesink.
fn mixer_flow(definition: &str, output: &str) -> Flow {
    let mut flow = Flow::new(format!("transition_api_{definition}"));
    let elem = |id: &str, ty: &str, props: Vec<(&str, PV)>| strom_types::Element {
        id: id.to_string(),
        element_type: ty.to_string(),
        properties: props.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    };
    let mut properties: HashMap<String, PV> = HashMap::from([
        (
            "compositor_preference".to_string(),
            PV::String("cpu".into()),
        ),
        ("num_inputs".to_string(), PV::UInt(2)),
    ]);
    if definition == "builtin.vision_mixer" {
        properties.insert("num_pips".to_string(), PV::UInt(1));
    }
    let computed_external_pads = strom::blocks::builtin::get_builder(definition)
        .and_then(|builder| builder.get_external_pads(&properties));
    flow.blocks.push(strom_types::BlockInstance {
        id: BLOCK.to_string(),
        block_definition_id: definition.to_string(),
        name: None,
        properties,
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    });
    let mut links = Vec::new();
    for input in 0..2 {
        flow.elements.push(elem(
            &format!("src{input}"),
            "videotestsrc",
            vec![("is-live", PV::Bool(true))],
        ));
        links.push((
            format!("src{input}:src"),
            format!("{BLOCK}:video_in_{input}"),
        ));
    }
    flow.elements.push(elem("out", "fakesink", vec![]));
    links.push((format!("{BLOCK}:{output}"), "out:sink".to_string()));
    flow.links.extend(
        links
            .into_iter()
            .map(|(from, to)| strom_types::Link { from, to }),
    );
    flow
}

async fn start(state: &AppState, flow: Flow) -> FlowId {
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert");
    state.start_flow(&flow_id).await.expect("start");
    flow_id
}

async fn take(app: &axum::Router, flow_id: FlowId, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/flows/{flow_id}/blocks/{BLOCK}/transition"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

/// The indices of the next `TransitionTriggered`.
async fn next_triggered(events: &mut broadcast::Receiver<StromEvent>) -> (usize, usize) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let StromEvent::TransitionTriggered {
                from_input,
                to_input,
                ..
            } = events.recv().await.expect("event stream")
            {
                break (from_input, to_input);
            }
        }
    })
    .await
    .expect("TransitionTriggered")
}

async fn select_preview(app: &axum::Router, flow_id: FlowId, source: Value) {
    let request = Request::builder()
        .method("PUT")
        .uri(format!("/api/flows/{flow_id}/blocks/{BLOCK}/preview"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "source": source }).to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "preview {source}");
}

/// The pads of a plain compositor are named only by the request, so a take
/// that leaves out either index must be refused, not run from input 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_compositor_requires_both_indices() {
    gst::init().unwrap();
    common::init_static_plugins();
    common::require_elements(ELEMENTS);
    let state = common::state::new();
    let flow_id = start(&state, mixer_flow("builtin.compositor", "video_out")).await;
    let app = strom::create_app_with_state(state.app()).await;

    // Every error from the take is a 400, so first show that the block takes.
    let (status, body) = take(
        &app,
        flow_id,
        json!({"from_input": 0, "to_input": 1, "transition_type": "cut"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    for request in [
        json!({"transition_type": "cut"}),
        json!({"to_input": 1, "transition_type": "cut"}),
        json!({"from_input": 0, "transition_type": "cut"}),
    ] {
        let (status, body) = take(&app, flow_id, request.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request}: {body}");
        let details = body["details"].as_str().unwrap_or_default();
        assert!(
            details.contains("from_input/to_input"),
            "{request}: refused for another reason: {body}"
        );
    }

    state.stop_flow(&flow_id).await.unwrap();
}

/// A vision mixer takes PGM to PVW whatever the request says, and both the
/// response message and the event name that pair.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vision_mixer_reports_the_pair_it_took() {
    gst::init().unwrap();
    common::init_static_plugins();
    common::require_elements(ELEMENTS);
    let state = common::state::new();
    let flow_id = start(&state, mixer_flow("builtin.vision_mixer", "pgm_out")).await;
    let app = strom::create_app_with_state(state.app()).await;
    let mut events = state.events().subscribe();

    // A new mixer has input 0 on PGM and input 1 on PVW, so each cut swaps
    // them. The request's indices name the opposite direction, or nothing.
    for (request, from, to) in [
        (
            json!({"from_input": 1, "to_input": 0, "transition_type": "cut"}),
            0,
            1,
        ),
        (json!({"transition_type": "cut"}), 1, 0),
    ] {
        let (status, body) = take(&app, flow_id, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["message"],
            format!("Transition cut started: input {from} -> {to}")
        );
        assert_eq!(next_triggered(&mut events).await, (from, to));
    }

    state.stop_flow(&flow_id).await.unwrap();
}

/// A PiP bus has no input index. The response then names no pair, and the
/// event carries the request's indices if it sent both. Otherwise it carries
/// the bus's, with 0 for the PiP: never one of each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_take_with_a_pip_bus_reports_the_requested_indices() {
    gst::init().unwrap();
    common::init_static_plugins();
    common::require_elements(ELEMENTS);
    let state = common::state::new();
    let flow_id = start(&state, mixer_flow("builtin.vision_mixer", "pgm_out")).await;
    let app = strom::create_app_with_state(state.app()).await;
    let mut events = state.events().subscribe();

    // PGM is input 0, PVW the PiP. The first take puts the PiP on PGM and
    // input 0 on PVW, the second swaps them back.
    select_preview(&app, flow_id, json!({"pip": 0})).await;
    let both = json!({"from_input": 1, "to_input": 1, "transition_type": "cut"});
    let one = json!({"to_input": 1, "transition_type": "cut"});
    let none = json!({"transition_type": "cut"});
    for (preview, request, reported) in [
        (None, &both, (1, 1)),
        (None, &both, (1, 1)),
        // PGM is input 0 again. One index is not a pair.
        (None, &one, (0, 0)),
        // PGM holds the PiP, PVW input 1.
        (Some(json!({"input": 1})), &none, (0, 1)),
    ] {
        if let Some(source) = preview {
            select_preview(&app, flow_id, source).await;
        }
        let (status, body) = take(&app, flow_id, request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["message"], "Transition cut started", "{request}");
        assert_eq!(next_triggered(&mut events).await, reported, "{request}");
    }

    state.stop_flow(&flow_id).await.unwrap();
}
