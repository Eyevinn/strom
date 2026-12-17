//! Regression tests for the wall-clock sample in `FlowDebugInfo` (issue #690).
//!
//! `/api/flows/{id}/debug` reports the pipeline's clock time, base time and running
//! time, but on the default monotonic clock none of them says what time it is on the
//! wall. `wall_clock_ns` is sampled from an independent realtime system clock, so it
//! is UTC whatever clock the flow runs on.
//!
//! The assertion that fails if the field regresses to the pipeline clock is the
//! negative one: on a monotonic flow `wall_clock_ns` must not be near
//! `clock_time_ns`.

use crate::common;

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use strom_types::flow::GStreamerClockType;
use strom_types::{Element, Flow, Link};

fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time is before the UNIX epoch")
        .as_nanos() as u64
}

fn element(id: &str, element_type: &str, x: f32) -> Element {
    Element {
        id: id.to_string(),
        element_type: element_type.to_string(),
        properties: HashMap::new(),
        position: [x, 200.0].into(),
        pad_properties: HashMap::new(),
    }
}

/// A flow that reaches PLAYING on the default (monotonic) clock.
fn monotonic_flow(name: &str) -> Flow {
    let mut flow = Flow::new(name);
    flow.elements.push(element("src", "videotestsrc", 100.0));
    flow.elements.push(element("sink", "fakesink", 300.0));
    flow.links.push(Link {
        from: "src:src".to_string(),
        to: "sink:sink".to_string(),
    });
    flow
}

/// On a monotonic flow `wall_clock_ns` is the UTC wall clock, and is not the
/// pipeline's clock. Reverting `get_debug_info()` to reuse the pipeline clock turns
/// the last assertion red.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debug_info_reports_wall_clock_on_a_monotonic_flow() {
    gstreamer::init().unwrap();
    let state = common::state::new();

    let flow = monotonic_flow("debug_wall_clock");
    assert_eq!(
        flow.properties.clock_type,
        GStreamerClockType::Monotonic,
        "the test bed is wrong: the flow is meant to run on the default clock"
    );
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow failed");
    state.start_flow(&flow_id).await.expect("start_flow failed");

    let before = now_unix_ns();
    let info = state
        .get_flow_debug_info(&flow_id)
        .await
        .expect("a running flow must have debug info");
    let after = now_unix_ns();

    state.stop_flow(&flow_id).await.expect("stop_flow failed");

    let wall = info
        .wall_clock_ns
        .expect("wall_clock_ns must be reported for a running flow");
    let clock = info
        .clock_time_ns
        .expect("clock_time_ns must be reported for a running flow");

    // Present and near the wall clock: between the two reads taken around the call,
    // with a margin for the realtime clock being stepped or slewed meanwhile.
    let margin = Duration::from_secs(5).as_nanos() as u64;
    assert!(
        wall + margin >= before && wall <= after + margin,
        "wall_clock_ns {} is not within 5 s of the wall clock ({}..{})",
        wall,
        before,
        after
    );

    // Not the pipeline clock. CLOCK_MONOTONIC counts from boot, which is decades
    // short of the UNIX epoch distance, so the two differ by years, never by seconds.
    let one_day = Duration::from_secs(24 * 3600).as_nanos() as u64;
    assert!(
        wall.abs_diff(clock) > one_day,
        "wall_clock_ns {} is close to clock_time_ns {} on a monotonic flow: it was \
         read from the pipeline clock, not from an independent realtime clock",
        wall,
        clock
    );
}
