//! The state a running flow reports does not go back to an earlier one when
//! its `state-changed` messages are handled late (#2141).
//!
//! The bus watch attaches to the thread-default main context of the thread that
//! starts the pipeline. A context of the test's own holds the messages until
//! `start()` has returned, which a busy main loop does now and then.

use crate::common;

use gstreamer as gst;
use std::collections::HashMap;
use strom::events::EventBroadcaster;
use strom_types::{Element, Flow, Link, PipelineState, PropertyValue, StromEvent};

fn element(id: &str, element_type: &str, properties: &[(&str, bool)]) -> Element {
    Element {
        id: id.to_string(),
        element_type: element_type.to_string(),
        properties: properties
            .iter()
            .map(|(name, value)| (name.to_string(), PropertyValue::Bool(*value)))
            .collect::<HashMap<_, _>>(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_state_changed_messages_leave_a_playing_flow_playing() {
    gst::init().unwrap();

    let mut flow = Flow::new("late_state_messages");
    flow.elements = vec![
        element("src", "audiotestsrc", &[("is-live", true)]),
        element("sink", "fakesink", &[("sync", false), ("async", false)]),
    ];
    flow.links.push(Link {
        from: "src:src".to_string(),
        to: "sink:sink".to_string(),
    });
    let events = EventBroadcaster::with_capacity(256);
    let mut event_rx = events.subscribe();
    let mut manager = common::manager::build_with(&flow, events, std::env::temp_dir())
        .expect("build pipeline");

    let context = gst::glib::MainContext::new();
    let started = context
        .with_thread_default(|| manager.start())
        .expect("a main context of the test's own")
        .expect("start pipeline");
    assert_eq!(started, PipelineState::Playing);
    assert_eq!(manager.get_state(), PipelineState::Playing);

    // One message at a time, so that no state in between goes unseen.
    while context.iteration(false) {
        assert_eq!(
            manager.get_state(),
            PipelineState::Playing,
            "a late bus message took the flow back"
        );
    }

    // The old READY message was among those handled.
    let mut announced = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        if let StromEvent::FlowStateChanged { state, .. } = event {
            announced.push(state);
        }
    }
    assert!(
        announced.iter().any(|state| state == "Ready"),
        "the READY message was not dispatched, got {announced:?}"
    );

    manager.stop().expect("stop pipeline");
}
