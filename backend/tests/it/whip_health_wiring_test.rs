//! The app hands its WHIP session manager to every flow it starts (#1576).
//!
//! The block health task reports a stalled WHIP slot only from the manager it
//! was given. The merge itself is unit-tested in `gst/pipeline/health.rs`; this
//! test covers the other half: the flow-start path of `AppState` must pass its
//! own manager on. Without the `set_whip_session_manager` call in
//! `AppState::start_flow` no stall is ever reported and nothing else shows it.

use crate::common;

use std::collections::HashMap;
use strom_types::{Element, Flow, Link};

fn element(id: &str, element_type: &str, x: f32) -> Element {
    Element {
        id: id.to_string(),
        element_type: element_type.to_string(),
        properties: HashMap::new(),
        position: [x, 200.0].into(),
        pad_properties: HashMap::new(),
    }
}

/// A flow with no WHIP block: the manager is handed over to every flow, not
/// only to flows that have one.
fn plain_flow(name: &str) -> Flow {
    let mut flow = Flow::new(name);
    flow.elements.push(element("src", "videotestsrc", 100.0));
    flow.elements.push(element("sink", "fakesink", 300.0));
    flow.links.push(Link {
        from: "src:src".to_string(),
        to: "sink:sink".to_string(),
    });
    flow
}

/// Fails if `start_flow` does not call `set_whip_session_manager` with the
/// app's own manager.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_started_flow_reads_stalls_from_the_apps_whip_session_manager() {
    gstreamer::init().unwrap();
    let state = common::state::new();

    let flow = plain_flow("whip_health_wiring");
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");

    let wired = {
        let pipelines = state.pipelines_read().await;
        let manager = pipelines
            .get(&flow_id)
            .expect("a started flow has a pipeline manager");
        manager.reads_whip_sessions_from(state.whip_session_manager())
    };

    state.stop_flow(&flow_id).await.expect("stop_flow failed");

    assert!(
        wired,
        "the flow's pipeline manager was not given the app's WhipSessionManager"
    );
}
