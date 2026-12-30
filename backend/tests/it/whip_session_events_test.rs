//! The app's WHIP session manager reports session starts and ends on the app's
//! event channel, under the flow that owns the endpoint (#1100).
//!
//! The teardown reasons are unit-tested in `whip_session_manager.rs`. This test
//! covers what only the app can get wrong: the manager must be given the app's
//! event broadcaster, and `AppState::start_flow` must stamp the endpoint config
//! with its flow id. A stand-in session is registered, so no publisher and no
//! `whipserversrc` are needed.

use crate::common;

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use gstreamer as gst;
use strom::whip_session_manager::{NewWhipSession, SessionActivity};
use strom_types::block::{BlockInstance, Position};
use strom_types::{Flow, PropertyValue, StromEvent, WhipSessionEndReason};

const BLOCK_ID: &str = "whip";
const ENDPOINT_ID: &str = "session-events";

fn whip_flow() -> Flow {
    let mut flow = Flow::new("whip_session_events");
    let properties = HashMap::from([
        (
            "endpoint_id".to_string(),
            PropertyValue::String(ENDPOINT_ID.to_string()),
        ),
        (
            "mode".to_string(),
            PropertyValue::String("audio".to_string()),
        ),
        ("max_sessions".to_string(), PropertyValue::Int(1)),
    ]);
    flow.blocks.push(BlockInstance {
        id: BLOCK_ID.to_string(),
        block_definition_id: "builtin.whip_input".to_string(),
        name: None,
        properties,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flows_whip_sessions_are_reported_on_the_apps_events() {
    gst::init().unwrap();
    common::init_static_plugins();
    if !common::plugins_available(&[
        "appsrc",
        "decodebin",
        "audioconvert",
        "audioresample",
        "capsfilter",
        "tee",
        "nicesrc",
        "nicesink",
        "fakesrc",
    ]) {
        return;
    }
    let state = common::state::new();
    let flow = whip_flow();
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");

    let mut rx = state.events().subscribe();
    let manager = state.whip_session_manager();
    let config = manager
        .get_endpoint_config(ENDPOINT_ID)
        .expect("start_flow registers the endpoint");
    let slot = config.allocate_slot("publisher").expect("a free slot");
    let registered = manager.register_session(NewWhipSession {
        resource_id: "publisher".to_string(),
        port: 1,
        element: gst::ElementFactory::make("fakesrc")
            .build()
            .expect("fakesrc is part of gstreamer core"),
        session_pipeline: gst::Pipeline::new(),
        endpoint_id: ENDPOINT_ID.to_string(),
        slot,
        config: config.clone(),
        cleanup_sent: Arc::new(AtomicBool::new(false)),
        activity: Arc::new(SessionActivity::new(
            Instant::now(),
            config.slot_output[slot].clone(),
        )),
    });
    assert!(registered, "session should register");

    state.stop_flow(&flow_id).await.expect("stop_flow failed");

    // (flow, block, reason); a start has no reason.
    let seen: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            StromEvent::WhipSessionStarted {
                flow_id, block_id, ..
            } => Some((flow_id, block_id, None)),
            StromEvent::WhipSessionEnded {
                flow_id,
                block_id,
                reason,
                ..
            } => Some((flow_id, block_id, Some(reason))),
            _ => None,
        })
        .collect();
    let block_id = BLOCK_ID.to_string();
    let stopped = Some(WhipSessionEndReason::FlowStopped);
    assert_eq!(
        seen,
        [
            (flow_id, block_id.clone(), None),
            (flow_id, block_id, stopped),
        ]
    );
}
