//! An ERROR from an `nvcodec` element is recorded as a GPU session failure
//! (#1335, ADR-021), and an ERROR from any other element is not.
//!
//! The element is the `cudadownload` stand-in, a factory registered without a
//! plugin, which the nvcodec check classifies by factory name. It is
//! process-global state, hence the own test target. The tracker and its
//! re-probe are injected, so no GPU is needed. CI does not run the real element
//! or a real NVENC session, and the bus handler registration in
//! `setup_bus_watch` is not driven here: this calls what the handler calls.

#[path = "common/cuda_download_stand_in.rs"]
mod stand_in;

use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::Arc;
use std::time::Duration;
use strom::gpu::{note_element_error_with, GpuSessionTracker};
use strom_types::api::GpuSessionState;

fn tracker() -> Arc<GpuSessionTracker> {
    Arc::new(GpuSessionTracker::new(true, Duration::from_secs(30)))
}

#[test]
fn an_error_from_an_nvcodec_element_is_recorded_and_probed() {
    gst::init().unwrap();
    assert!(
        stand_in::register(),
        "the cudadownload stand-in is in place"
    );
    let element = gst::ElementFactory::make("cudadownload").build().unwrap();
    let flow_id = uuid::Uuid::new_v4();

    let t = tracker();
    let handle = note_element_error_with(&t, flow_id, &element, "init failed", || {
        Err("no session".to_string())
    })
    .expect("a re-probe starts");
    handle.join().unwrap();

    let info = t.info();
    assert_eq!(info.state, GpuSessionState::Failed);
    let failure = info.last_failure.expect("failure recorded");
    assert_eq!(failure.flow_id, flow_id.to_string());
    assert_eq!(failure.element, element.name().to_string());
    assert_eq!(failure.error, "init failed");
}

#[test]
fn an_error_from_another_element_is_ignored() {
    gst::init().unwrap();
    let element = gst::ElementFactory::make("fakesink").build().unwrap();
    let t = tracker();
    let handle = note_element_error_with(&t, uuid::Uuid::new_v4(), &element, "boom", || Ok(()));
    assert!(handle.is_none());
    assert!(t.info().last_failure.is_none());
}
