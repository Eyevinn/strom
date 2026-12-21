//! A flow that fails to start says which block failed and why (#1362).
//!
//! `start()` used to report only "Failed to reach READY: ..."; the element's
//! own error went to the bus and the WebSocket event, never to the caller.
//! `start_flow` puts the text of the error `start()` returns in
//! `ErrorResponse.details`, so these tests read it from `start()`.
//!
//! The element is a stand-in under its own factory name, whose NULL to READY
//! transition posts a `LibraryError::Init` error and fails. The case where the
//! element is an nvcodec one is in `start_error_gpu_cause_test`, a test target
//! of its own because it registers a stand-in under a real nvcodec name.

use crate::common;
use gstreamer as gst;
use std::collections::HashMap;
use strom_types::{Element, Flow};

#[path = "../common/failing_start_stand_in.rs"]
mod stand_in;

const FACTORY: &str = "stromtestfailingstart";

fn failing_flow(element_id: &str) -> Flow {
    let mut flow = Flow::new("start_error_names_block");
    flow.elements.push(Element {
        id: element_id.to_string(),
        element_type: FACTORY.to_string(),
        properties: HashMap::new(),
        position: [100.0, 200.0].into(),
        pad_properties: HashMap::new(),
    });
    flow
}

/// Start `flow` and return the text of the error.
fn start_error(flow: &Flow) -> String {
    gst::init().unwrap();
    assert!(
        stand_in::register(FACTORY),
        "the failing-start stand-in is in place"
    );
    static LOOP: std::sync::Once = std::sync::Once::new();
    LOOP.call_once(strom::gst::start_glib_main_loop);

    let mut manager = common::manager::build(flow).expect("build the pipeline");
    let error = manager
        .start()
        .expect_err("a flow whose element fails READY does not start");
    let _ = manager.stop();
    error.to_string()
}

// Multi-thread runtime: building a `PipelineManager` expands blocks inside
// `tokio::task::block_in_place`, which panics outside one.
/// An element named as a block's element is: `block_id:element`. The error
/// names the block and carries the element's text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_names_the_block_and_the_error_text() {
    let text = start_error(&failing_flow("enc_pgm:enc"));
    assert!(
        text.contains(&format!("block 'enc_pgm': {}", stand_in::ERROR_TEXT)),
        "the start error does not name the block and the cause: {text}"
    );
    assert!(
        !text.contains("GPU"),
        "an element that is not from nvcodec is not reported as a GPU failure: {text}"
    );
}

/// An element placed in the flow directly is named by its own id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_names_an_element_outside_a_block() {
    let text = start_error(&failing_flow("enc"));
    assert!(
        text.contains(&format!("element 'enc': {}", stand_in::ERROR_TEXT)),
        "the start error does not name the element and the cause: {text}"
    );
}
