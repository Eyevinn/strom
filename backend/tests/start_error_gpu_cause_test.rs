//! A flow whose nvcodec element cannot open its GPU session says so in the
//! start error (#1362, ADR-003).
//!
//! The element is the failing-start stand-in registered as `nvh264enc`, a
//! factory without a plugin, which the nvcodec check (`is_nvcodec_element`,
//! #1335) classifies by factory name. Registered under a real name, it is
//! process-global state, hence the own test target. CI has no NVIDIA host: a
//! real `nvh264enc` failing to open a session is not run here. On a host that
//! has the real element the test skips.

pub mod common;
#[path = "common/failing_start_stand_in.rs"]
mod stand_in;

use gstreamer as gst;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use strom::gpu::{install_tracker_for_test, GpuSessionTracker};
use strom_types::{Element, Flow};

// Multi-thread runtime: building a `PipelineManager` expands blocks inside
// `tokio::task::block_in_place`, which panics outside one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_from_an_nvcodec_element_names_the_gpu_cause() {
    gst::init().unwrap();
    if !stand_in::register("nvh264enc") {
        common::skip_notice(
            "skipped: the host has a real nvh264enc, the stand-in cannot take its name",
        );
        return;
    }
    // The ERROR also reaches the GPU session tracker, which would start a
    // re-probe of the real encoder. A tracker with no probe to run keeps that
    // out of this test.
    let _ = install_tracker_for_test(Arc::new(GpuSessionTracker::new(
        false,
        Duration::from_secs(30),
    )));
    strom::gst::start_glib_main_loop();

    let mut flow = Flow::new("start_error_gpu_cause");
    flow.elements.push(Element {
        id: "enc_pgm:enc".to_string(),
        element_type: "nvh264enc".to_string(),
        properties: HashMap::new(),
        position: [100.0, 200.0].into(),
        pad_properties: HashMap::new(),
    });

    let mut manager = common::manager::build(&flow).expect("build the pipeline");
    let error = manager
        .start()
        .expect_err("a flow whose encoder fails READY does not start");
    let _ = manager.stop();

    let text = error.to_string();
    assert!(
        text.contains(&format!(
            "block 'enc_pgm': could not open a GPU session: {}",
            stand_in::ERROR_TEXT
        )),
        "the start error does not name the block and the GPU cause: {text}"
    );
}
