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

/// An appsink whose callback returns `FlowError::Error` without posting
/// anything, as the culprit in the field does.
fn failing_appsink(name: &str) -> gstreamer_app::AppSink {
    let sink = gst::ElementFactory::make("appsink")
        .name(name)
        .property("sync", false)
        .build()
        .unwrap()
        .downcast::<gstreamer_app::AppSink>()
        .unwrap();
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(|_| Err(gst::FlowError::Error))
            .build(),
    );
    sink
}

fn wait_for_flow_error(pad: &gst::Pad) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while pad.last_flow_result() != Err(gst::FlowError::Error) {
        assert!(
            Instant::now() < deadline,
            "the error never reached {}",
            pad.name()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The vision mixer keeps its branches in bins behind ghost pads. Here the
/// failing appsink sits inside a bin reached through the bin's sink ghost pad:
/// `videotestsrc ! queue_pre ! [bin: sink ghost -> culprit_sink]`. The peer of
/// `queue_pre`'s src pad is the ghost pad, so the walk has to enter the bin.
#[test]
fn the_walk_enters_a_bin_through_its_sink_ghost_pad() {
    gst::init().unwrap();

    let pipeline = gst::Pipeline::with_name("ghost_in");
    let src = make("videotestsrc", "src");
    let queue_pre = make("queue", "queue_pre");
    let bin = gst::Bin::with_name("bin");
    let culprit = failing_appsink("culprit_sink");
    bin.add(&culprit).unwrap();
    let ghost = gst::GhostPad::builder_with_target(&culprit.static_pad("sink").unwrap())
        .unwrap()
        .name("sink")
        .build();
    bin.add_pad(&ghost).unwrap();

    pipeline
        .add_many([&src, &queue_pre, bin.upcast_ref()])
        .unwrap();
    gst::Element::link_many([&src, &queue_pre, bin.upcast_ref()]).unwrap();

    pipeline.set_state(gst::State::Playing).unwrap();
    wait_for_flow_error(&queue_pre.static_pad("src").unwrap());

    let found = identify_first_flow_error(queue_pre.upcast_ref());
    pipeline.set_state(gst::State::Null).unwrap();

    let found = found.expect("a fatal flow return is held below the queue");
    assert_eq!(found.element_name, "culprit_sink");
    assert_eq!(found.element_path, "ghost_in/bin/culprit_sink");
    assert_eq!(found.pad_name, "src");
    assert_eq!(found.flow, gst::FlowError::Error);
}

/// The walk also has to leave a bin through a src ghost pad:
/// `videotestsrc ! [bin: queue_in -> src ghost] ! culprit_sink`. The peer of
/// `queue_in`'s src pad is the inside of the ghost pad, which belongs to no
/// element; the culprit is on the other side of the ghost pad.
#[test]
fn the_walk_leaves_a_bin_through_its_src_ghost_pad() {
    gst::init().unwrap();

    let pipeline = gst::Pipeline::with_name("ghost_out");
    let src = make("videotestsrc", "src");
    let bin = gst::Bin::with_name("bin");
    let queue_in = make("queue", "queue_in");
    bin.add(&queue_in).unwrap();
    let ghost = gst::GhostPad::builder_with_target(&queue_in.static_pad("src").unwrap())
        .unwrap()
        .name("src")
        .build();
    bin.add_pad(&ghost).unwrap();
    // The bin needs a sink side for the source to feed.
    let sink_ghost = gst::GhostPad::builder_with_target(&queue_in.static_pad("sink").unwrap())
        .unwrap()
        .name("sink")
        .build();
    bin.add_pad(&sink_ghost).unwrap();
    let culprit = failing_appsink("culprit_sink");

    pipeline
        .add_many([&src, bin.upcast_ref(), culprit.upcast_ref()])
        .unwrap();
    gst::Element::link_many([&src, bin.upcast_ref(), culprit.upcast_ref()]).unwrap();

    pipeline.set_state(gst::State::Playing).unwrap();
    wait_for_flow_error(&queue_in.static_pad("src").unwrap());

    let found = identify_first_flow_error(queue_in.upcast_ref());
    pipeline.set_state(gst::State::Null).unwrap();

    let found = found.expect("a fatal flow return is held below the queue");
    assert_eq!(found.element_name, "culprit_sink");
    assert_eq!(found.element_path, "ghost_out/culprit_sink");
    assert_eq!(found.pad_name, "src");
    assert_eq!(found.flow, gst::FlowError::Error);
}
