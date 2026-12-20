//! An error from a WHIP Output session the reconnect supervisor rebuilt is a
//! `PipelineWarning` without `contained`, not a `PipelineError` (#1564, ADR-020);
//! an error from the first session keeps being a `PipelineError`.
//!
//! The errors are posted on a started `PipelineManager`'s bus by real `whipsink`
//! elements named as the block names its sessions, `{id}:whipsink_session_{n}`,
//! so the handler `setup_bus_watch` registers classifies them. This does not run
//! a reconnect: a whipsink that never started posts nothing by itself. What a
//! real reconnect against a restarting server produces is the post-merge check
//! in the PR; the end-to-end guard (a stub answering 404 while the server is
//! down) is not in this file.
//!
//! With the check in `bus.rs` removed, the first test fails at "no
//! PipelineWarning"; with it matching generation 0 as well, the second fails.
//!
//! It starts the process-wide GLib main loop, so it has its own test target.

pub mod common;

use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::events::EventBroadcaster;
use strom_types::{Flow, Link, StromEvent};
use tokio::sync::broadcast::{error::TryRecvError, Receiver};

const DEADLINE: Duration = Duration::from_secs(10);

fn flow() -> Flow {
    let mut flow = Flow::new("whip_output_session_error");
    for (id, kind, x) in [("src", "videotestsrc", 100.0), ("sink", "fakesink", 300.0)] {
        flow.elements.push(strom_types::Element {
            id: id.to_string(),
            element_type: kind.to_string(),
            properties: std::collections::HashMap::new(),
            position: [x, 200.0].into(),
            pad_properties: std::collections::HashMap::new(),
        });
    }
    flow.links.push(Link {
        from: "src:src".to_string(),
        to: "sink:sink".to_string(),
    });
    flow
}

/// Post an error from a `whipsink` named `name` on the flow's bus and return the
/// first event the flow broadcasts about it, or panic at [`DEADLINE`].
async fn event_for_error_from(name: &str) -> StromEvent {
    strom::gst::start_glib_main_loop();
    let flow = flow();
    let flow_id = flow.id;
    let events = EventBroadcaster::with_capacity(32);
    let mut rx: Receiver<StromEvent> = events.subscribe();
    let mut manager = common::manager::build_with(&flow, events, std::env::temp_dir())
        .expect("build the pipeline");
    manager.start().expect("start the pipeline");

    let whipsink = gst::ElementFactory::make("whipsink")
        .name(name)
        .build()
        .expect("whipsink");
    manager
        .pipeline()
        .add(&whipsink)
        .expect("add the whipsink to the flow's pipeline");
    manager
        .pipeline()
        .bus()
        .expect("the pipeline has a bus")
        .post(
            gst::message::Error::builder(gst::CoreError::Failed, "endpoint not found")
                .src(&whipsink)
                .build(),
        )
        .expect("post the error");

    let deadline = Instant::now() + DEADLINE;
    let found = loop {
        match rx.try_recv() {
            Ok(event @ (StromEvent::PipelineError { .. } | StromEvent::PipelineWarning { .. })) => {
                let mine = match &event {
                    StromEvent::PipelineError {
                        flow_id: id,
                        source,
                        ..
                    }
                    | StromEvent::PipelineWarning {
                        flow_id: id,
                        source,
                        ..
                    } => *id == flow_id && source.as_deref() == Some(name),
                    _ => false,
                };
                if mine {
                    break Some(event);
                }
            }
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => {
                if Instant::now() >= deadline {
                    break None;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(TryRecvError::Closed) => break None,
        }
    };
    // The flow may already have ended on the error; this test is about the event.
    let _ = manager.stop();
    found.unwrap_or_else(|| {
        panic!(
            "no PipelineError or PipelineWarning for '{}' within {:?} of posting its error",
            name, DEADLINE
        )
    })
}

// Multi-thread runtime: building a `PipelineManager` expands blocks inside
// `tokio::task::block_in_place`, which panics outside one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_from_a_rebuilt_session_is_a_warning_and_the_first_session_keeps_its_error() {
    if !common::plugins_available(&["whipsink", "videotestsrc", "fakesink"]) {
        return;
    }
    // Both in one test: they share the process's main loop, and run one after
    // the other so each flow's bus is its own.
    match event_for_error_from("wo:whipsink_session_1").await {
        StromEvent::PipelineWarning { contained, .. } => assert!(
            contained.is_none(),
            "the warning must not be contained: a consumer would mark the output stopped"
        ),
        other => panic!("no PipelineWarning for a rebuilt session, got {:?}", other),
    }
    match event_for_error_from("wo:whipsink_session_0").await {
        StromEvent::PipelineError { .. } => {}
        other => panic!(
            "the first session's error must stay a PipelineError, got {:?}",
            other
        ),
    }
}
