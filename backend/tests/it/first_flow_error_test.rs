//! When a bus error arrives, the log has to name the element that first
//! returned the fatal flow error, not only the queue that posted
//! "Internal data stream error" (#1413).
//!
//! The flow: `videotestsrc ! queue_pre ! tee`, with one branch ending in a
//! `queue_branch ! culprit_sink` whose appsink callback returns
//! `FlowError::Error` without posting anything, and one branch into a
//! `fakesink`. The error comes back up through the tee to `queue_pre`.

use gstreamer as gst;
use gstreamer::prelude::*;
use std::time::{Duration, Instant};
use strom::gst::flow_error::identify_first_flow_error;

fn make(factory: &str, name: &str) -> gst::Element {
    gst::ElementFactory::make(factory)
        .name(name)
        .build()
        .unwrap_or_else(|e| panic!("{factory} is a core element: {e}"))
}

#[test]
fn the_element_that_returned_the_error_is_named_not_the_queue() {
    gst::init().unwrap();

    let pipeline = gst::Pipeline::with_name("first_flow_error");
    let src = make("videotestsrc", "src");
    let queue_pre = make("queue", "queue_pre");
    let tee = make("tee", "tee");
    let queue_branch = make("queue", "queue_branch");
    let queue_other = make("queue", "queue_other");
    let other_sink = make("fakesink", "other_sink");
    other_sink.set_property("sync", false);

    let culprit = gst::ElementFactory::make("appsink")
        .name("culprit_sink")
        .property("sync", false)
        .build()
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    culprit.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(|_| Err(gst::FlowError::Error))
            .build(),
    );

    pipeline
        .add_many([
            &src,
            &queue_pre,
            &tee,
            &queue_branch,
            culprit.upcast_ref(),
            &queue_other,
            &other_sink,
        ])
        .unwrap();
    gst::Element::link_many([&src, &queue_pre, &tee]).unwrap();
    gst::Element::link_many([&tee, &queue_branch, culprit.upcast_ref()]).unwrap();
    gst::Element::link_many([&tee, &queue_other, &other_sink]).unwrap();

    pipeline.set_state(gst::State::Playing).unwrap();

    // Wait until the error has come back up to the queue in front of the tee,
    // the element that posts it in the field.
    let queue_src = queue_pre.static_pad("src").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while queue_src.last_flow_result() != Err(gst::FlowError::Error) {
        assert!(
            Instant::now() < deadline,
            "the error never reached the queue in front of the tee"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let found = identify_first_flow_error(queue_pre.upcast_ref());
    let healthy = identify_first_flow_error(queue_other.upcast_ref());
    pipeline.set_state(gst::State::Null).unwrap();

    let found = found.expect("a fatal flow return is held below the queue");
    assert_eq!(found.element_name, "culprit_sink");
    assert_ne!(found.element_name, "queue_pre");
    assert_eq!(found.element_path, "first_flow_error/culprit_sink");
    assert_eq!(found.flow, gst::FlowError::Error);
    assert!(
        healthy.is_none(),
        "the healthy branch holds no fatal result: {healthy:?}"
    );
}
