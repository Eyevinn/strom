//! The vision mixer test harness explains a failed start (#1494).
//!
//! `vision_mixer_cpu_input_memory_test` failed once on a Linux runner with
//! `start()` reporting "current: Paused, pending: Playing" and nothing else, so
//! the element that refused PLAYING stayed unknown. `Running::try_start_with`
//! now returns an `Err` that names the bus errors (or says none arrived) and
//! every element not in Playing. This test forces a start failure through it and
//! checks that text, so the next such flake names its element.
//!
//! The failure is forced as in `pipeline_start_failure_test`: `identity
//! error-after=1` errors on the first buffer, during preroll. Core elements
//! and `audiotestsrc` only, so it runs in CI.

use std::time::Duration;

use strom_types::{Flow, Link, PropertyValue};

use crate::common;
use crate::vision_mixer_input_format::{collect_bus_errors, describe_start_failure, elem, Running};

fn failing_flow(error_after: i64) -> Flow {
    let mut flow = Flow::new("vm_start_failure");
    flow.elements.push(elem("src", "audiotestsrc", vec![]));
    flow.elements.push(elem(
        "fail",
        "identity",
        vec![("error-after", PropertyValue::Int(error_after))],
    ));
    flow.elements.push(elem("sink", "fakesink", vec![]));
    flow.links.push(Link {
        from: "src:src".to_string(),
        to: "fail:sink".to_string(),
    });
    flow.links.push(Link {
        from: "fail:src".to_string(),
        to: "sink:sink".to_string(),
    });
    flow
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn failed_start_names_the_failing_element_and_its_states() {
    gstreamer::init().unwrap();
    common::init_static_plugins();

    let err = Running::try_start_with("mixer", failing_flow(1), |_| {})
        .err()
        .expect("a pipeline whose identity errors in preroll must not start");

    // The start error itself.
    assert!(err.contains("start failed:"), "{err}");
    assert!(err.contains("pending: Playing"), "{err}");
    // The bus error, with the element that posted it.
    assert!(err.contains("bus error from fail:"), "{err}");
    assert!(!err.contains("no bus error arrived"), "{err}");
    // The element that never reached Playing, with its states. The sink never
    // prerolled, so it cannot be Playing.
    assert!(err.contains("elements not in Playing:"), "{err}");
    assert!(err.contains("sink (fakesink): current="), "{err}");
    assert!(err.contains(", pending="), "{err}");
}

/// The text when no bus error arrived says so, rather than leaving it out.
#[test]
fn failure_text_says_when_no_bus_error_arrived() {
    let text = describe_start_failure(
        "boom",
        &[],
        &["sink (fakesink): current=Ready, pending=Paused".into()],
    );
    assert!(text.contains("no bus error arrived"), "{text}");
    assert!(
        text.contains("sink (fakesink): current=Ready, pending=Paused"),
        "{text}"
    );

    // And the collector returns empty, after its wait, when nothing was sent.
    let events = strom::events::EventBroadcaster::with_capacity(4);
    let mut receiver = events.subscribe();
    assert!(collect_bus_errors(&mut receiver, Duration::from_millis(50)).is_empty());
}

/// Control: a healthy flow still starts through `try_start_with`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial(gl)]
async fn healthy_flow_starts_through_try_start_with() {
    gstreamer::init().unwrap();
    common::init_static_plugins();
    let mut flow = failing_flow(-1);
    // `try_start_with` looks up `pgmsink` after a successful start.
    flow.elements.pop();
    flow.elements.push(elem(
        "pgmsink",
        "appsink",
        vec![("sync", PropertyValue::Bool(false))],
    ));
    flow.links.pop();
    flow.links.push(Link {
        from: "fail:src".to_string(),
        to: "pgmsink:sink".to_string(),
    });
    let running = match Running::try_start_with("mixer", flow, |_| {}) {
        Ok(r) => r,
        Err(e) => panic!("healthy flow did not start: {e}"),
    };
    running.stop();
}
