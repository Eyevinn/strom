//! An error from a WHIP Output session the reconnect supervisor rebuilt is a
//! `PipelineWarning` without `contained`, not a `PipelineError` (#1564, ADR-020);
//! an error from the first session keeps being a `PipelineError`.
//!
//! The errors are posted on a started `PipelineManager`'s bus by real `whipsink`
//! elements named as the block names its sessions, `{id}:whipsink_session_{n}`,
//! so the handler `setup_bus_watch` registers classifies them. This does not run
//! a reconnect: a whipsink that never started posts nothing by itself. The
//! end-to-end guard, a real reconnect against a server that goes down and comes
//! back, is `whip_output_reconnect_test`
//! (`whip_output_flow_reports_no_pipeline_error_while_reconnecting`).
//!
//! The walk from the error source to the session is covered from both sides: an
//! element that is not a `whipsink` but is named like a session is left alone
//! (#1357), and an element inside a rebuilt session is found.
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
use strom_types::{Flow, Link, PipelineState, StromEvent};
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

/// Where the posted error comes from.
#[derive(Clone, Copy)]
enum Source {
    /// A real `whipsink` with this name.
    Whipsink(&'static str),
    /// An element that is not a `whipsink`, with this name.
    Fakesink(&'static str),
    /// An `identity` named `child`, inside a real `whipsink` named `session`.
    ChildOf {
        session: &'static str,
        child: &'static str,
    },
}

impl Source {
    /// The name of the element that posts the error.
    fn name(&self) -> &'static str {
        match self {
            Source::Whipsink(name) | Source::Fakesink(name) => name,
            Source::ChildOf { child, .. } => child,
        }
    }
}

/// Post an error from `source` on the flow's bus and return the first event the
/// flow broadcasts about it, or panic at [`DEADLINE`].
async fn event_for_error_from(source: Source) -> StromEvent {
    let name = source.name();
    strom::gst::start_glib_main_loop();
    let flow = flow();
    let flow_id = flow.id;
    let events = EventBroadcaster::with_capacity(32);
    let mut rx: Receiver<StromEvent> = events.subscribe();
    let mut manager = common::manager::build_with(&flow, events, std::env::temp_dir())
        .expect("build the pipeline");
    manager.start().expect("start the pipeline");

    let (top, poster) = match source {
        Source::Whipsink(name) => {
            let whipsink = gst::ElementFactory::make("whipsink")
                .name(name)
                .build()
                .expect("whipsink");
            (whipsink.clone(), whipsink)
        }
        Source::Fakesink(name) => {
            let sink = gst::ElementFactory::make("fakesink")
                .name(name)
                .build()
                .expect("fakesink");
            (sink.clone(), sink)
        }
        Source::ChildOf { session, child } => {
            let whipsink = gst::ElementFactory::make("whipsink")
                .name(session)
                .build()
                .expect("whipsink");
            let child = gst::ElementFactory::make("identity")
                .name(child)
                .build()
                .expect("identity");
            whipsink
                .downcast_ref::<gst::Bin>()
                .expect("whipsink is a bin")
                .add(&child)
                .expect("add the child to the whipsink");
            (whipsink, child)
        }
    };
    manager
        .pipeline()
        .add(&top)
        .expect("add the element to the flow's pipeline");
    manager
        .pipeline()
        .bus()
        .expect("the pipeline has a bus")
        .post(
            gst::message::Error::builder(gst::CoreError::Failed, "endpoint not found")
                .src(&poster)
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
    // The posting element never ran, so take it out before the flow stops: the
    // stop is then about the flow's own elements. It must succeed and leave the
    // pipeline in NULL, or its elements are dropped while PLAYING.
    let _ = top.set_state(gst::State::Null);
    manager
        .pipeline()
        .remove(&top)
        .expect("remove the posting element from the pipeline");
    assert_eq!(
        manager.stop().expect("the flow stops"),
        PipelineState::Null,
        "the flow did not stop in NULL"
    );
    assert_eq!(manager.pipeline().current_state(), gst::State::Null);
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
    // All in one test: they share the process's main loop, and run one after
    // the other so each flow's bus is its own.
    match event_for_error_from(Source::Whipsink("wo:whipsink_session_1")).await {
        StromEvent::PipelineWarning { contained, .. } => assert!(
            contained.is_none(),
            "the warning must not be contained: a consumer would mark the output stopped"
        ),
        other => panic!("no PipelineWarning for a rebuilt session, got {:?}", other),
    }
    match event_for_error_from(Source::Whipsink("wo:whipsink_session_0")).await {
        StromEvent::PipelineError { .. } => {}
        other => panic!(
            "the first session's error must stay a PipelineError, got {:?}",
            other
        ),
    }
    // Found by what the element is, not by what it is called (#1357).
    match event_for_error_from(Source::Fakesink("x_session_1")).await {
        StromEvent::PipelineError { .. } => {}
        other => panic!(
            "an element that is not a whipsink must keep its PipelineError, got {:?}",
            other
        ),
    }
    // An error from inside a rebuilt session is the session's.
    let inside = Source::ChildOf {
        session: "wo:whipsink_session_1",
        child: "wo_session_child",
    };
    match event_for_error_from(inside).await {
        StromEvent::PipelineWarning { contained, .. } => assert!(contained.is_none()),
        other => panic!(
            "an error from inside a rebuilt session must be a PipelineWarning, got {:?}",
            other
        ),
    }
}
