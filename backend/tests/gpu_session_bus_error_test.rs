//! An ERROR from an `nvcodec` element is recorded as a GPU session failure
//! (#1335, ADR-021), and an ERROR from any other element is not.
//!
//! The element is the `cudadownload` stand-in, a factory registered without a
//! plugin, which the nvcodec check classifies by factory name. It is
//! process-global state, hence the own test target. The tracker and its
//! re-probe are injected, so no GPU is needed. CI does not run the real element
//! or a real NVENC session. Two tests call `note_element_error_with` directly;
//! the last one drives the real registration: a `PipelineManager` is started,
//! so `setup_bus_watch` connects the handler, and an ERROR is posted on the
//! flow's bus with the stand-in as its source.

pub mod common;
#[path = "common/cuda_download_stand_in.rs"]
mod stand_in;

use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::Arc;
use std::time::Duration;
use strom::gpu::{install_tracker_for_test, note_element_error_with, GpuSessionTracker};
use strom_types::api::GpuSessionState;
use strom_types::{Flow, Link};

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

/// AC5: an ERROR posted on a running flow's bus reaches the tracker through the
/// handler `setup_bus_watch` registers. Drops of that registration, or a
/// wrong flow id in it, fail here and nowhere else.
///
/// Drives the production path: `PipelineManager::start` calls
/// `setup_bus_watch`, which adds the signal watch and connects the handler; the
/// watch dispatches on the GLib main loop Strom starts with
/// `start_glib_main_loop`. The process-wide tracker is replaced through the
/// test seam, because the default one is `no_gpu` without an nvcodec encoder.
// Multi-thread runtime: building a `PipelineManager` expands blocks inside
// `tokio::task::block_in_place`, which panics outside one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_on_the_flow_bus_is_recorded_through_the_registered_handler() {
    gst::init().unwrap();
    assert!(
        stand_in::register(),
        "the cudadownload stand-in is in place"
    );
    let t = tracker();
    assert!(
        install_tracker_for_test(t.clone()),
        "no one has read the process-wide tracker before this test"
    );
    strom::gst::start_glib_main_loop();

    let mut flow = Flow::new("gpu_session_bus_error");
    flow.elements.push(strom_types::Element {
        id: "src".to_string(),
        element_type: "videotestsrc".to_string(),
        properties: std::collections::HashMap::new(),
        position: [100.0, 200.0].into(),
        pad_properties: std::collections::HashMap::new(),
    });
    flow.elements.push(strom_types::Element {
        id: "sink".to_string(),
        element_type: "fakesink".to_string(),
        properties: std::collections::HashMap::new(),
        position: [300.0, 200.0].into(),
        pad_properties: std::collections::HashMap::new(),
    });
    flow.links.push(Link {
        from: "src:src".to_string(),
        to: "sink:sink".to_string(),
    });
    let flow_id = flow.id;

    let mut manager = common::manager::build(&flow).expect("build the pipeline");
    manager.start().expect("start the pipeline");

    // The source of the message is the stand-in, as an nvcodec element would be.
    let element = gst::ElementFactory::make("cudadownload").build().unwrap();
    manager
        .pipeline()
        .bus()
        .expect("the pipeline has a bus")
        .post(
            gst::message::Error::builder(gst::CoreError::Failed, "session init failed")
                .src(&element)
                .build(),
        )
        .expect("post the error");

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let failure = loop {
        if let Some(failure) = t.info().last_failure {
            break Some(failure);
        }
        if std::time::Instant::now() >= deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    // The flow may already have ended on the error; this test is about the tracker.
    let _ = manager.stop();

    let failure = failure.expect(
        "no GPU session failure was recorded within 10 s of an ERROR from an nvcodec element \
         on the flow bus: the handler setup_bus_watch registers did not run or did not \
         record it",
    );
    assert_eq!(failure.flow_id, flow_id.to_string());
    assert_eq!(failure.element, element.name().to_string());
    assert!(
        failure.error.contains("session init failed"),
        "the error text is kept: {}",
        failure.error
    );
}
