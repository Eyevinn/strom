//! A recording branch that fails must not stop the source that feeds it.
//!
//! A source with several consumers feeds them through a `tee`, and the tee
//! hands a branch's flow return back upstream: `ERROR` or `NOT_NEGOTIATED` from
//! a recorder stopped the source and every other branch with it (#759, #1075,
//! #962). The recorder's input contains its branch's failures
//! (`blocks::builtin::branch_guard`).
//!
//! Each test builds the recorder through the real `RecorderBuilder` and feeds it
//! from a live H.264 source through a `tee`, as the pipeline does for a source
//! with several consumers (`allow-not-linked`, as in `construction.rs`). The
//! other leg of the tee is a counting `appsink`. The branch's failure is made
//! by installing a chain function on the recorder's own `multifilesink` sink
//! pad that refuses every buffer with the flow return under test: the recorder
//! is the real one, and the refusal is where a muxer or file sink would answer.
//!
//! The tests fail with the boundary removed (`build_ts_passthrough` made to use
//! a plain `identity` instead of `branch_guard_input`): the counting leg then
//! stops within a buffer or two of the refusal, and the source posts "Internal data stream error".
//! `a_buffer_without_pts_into_mp4_does_not_stop_the_source` is the exception:
//! the recorder's muxer-intake probe already drops a buffer without PTS, so it
//! passes with or without the boundary and guards the end-to-end claim only.

use crate::recorder::{self, *};

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use strom_types::PropertyValue;

/// Fewest buffers the counting leg must receive in `WINDOW`: a third of what a
/// 30 fps source delivers, so only a stopped source falls short.
const MIN_IN_WINDOW: u64 = 20;

/// How long the counting leg is watched after the failure. Stated here so a
/// reader sees what "keeps running" means in these tests.
const WINDOW: Duration = Duration::from_secs(2);

/// How long a test waits for something that must happen. A slow runner can
/// fall behind real time; a stopped source never gets there however long this is.
const DEADLINE: Duration = Duration::from_secs(30);

fn plugins_ready() -> bool {
    let mut required: Vec<&str> = recorder::REQUIRED.to_vec();
    required.extend(["tee", "appsink", "capsfilter"]);
    crate::common::plugins_available(&required)
}

/// Sets the pipeline to NULL when the test ends, also when an assertion fails.
struct Running(gst::Pipeline);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

/// A live H.264 source into a `tee`, with a counting `appsink` on one leg.
/// Returns the tee, for the caller to link the recorder on, and the count.
fn source_with_counting_leg(pipeline: &gst::Pipeline) -> (gst::Element, Arc<AtomicU64>) {
    let encoder = video_source(pipeline, -1, true);
    let tee = gst::ElementFactory::make("tee")
        .property("allow-not-linked", true)
        .build()
        .expect("tee");

    let counter = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&counter);
    let appsink = gst_app::AppSink::builder().build();
    appsink.set_property("sync", false);
    appsink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let _ = sink.pull_sample();
                count.fetch_add(1, Ordering::Relaxed);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );

    pipeline
        .add_many([&tee, appsink.upcast_ref::<gst::Element>()])
        .unwrap();
    encoder.link(&tee).expect("link encoder to tee");
    tee.link(&appsink).expect("link tee to counting appsink");
    (tee, counter)
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Make the recorder's `multifilesink` refuse every buffer with `refusal`.
/// Returns how many buffers reached it.
fn refuse_at_sink(
    pipeline: &gst::Pipeline,
    instance_id: &str,
    refusal: gst::FlowError,
) -> Arc<AtomicU64> {
    let sink = pipeline
        .by_name(&format!("{instance_id}:multifilesink"))
        .expect("recorder has a multifilesink");
    // Nothing is ever accepted, so the sink would wait for preroll for ever and
    // hold the pipeline's state change back.
    sink.set_property("async", false);
    let calls = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&calls);
    // A BUFFER probe that takes the buffer and answers `Handled` with
    // `refusal` as the flow return: the push into the sink fails as if the
    // sink itself had refused it. Test-only, so the probe may count with
    // SeqCst.
    sink.static_pad("sink")
        .expect("multifilesink sink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = info.data.take();
            info.flow_res = Err(refusal);
            gst::PadProbeReturn::Handled
        });
    calls
}

/// Fail unless the source and the counting leg ran through `WINDOW` and no
/// element outside the recorder posted an error.
fn assert_source_kept_running(pipeline: &gst::Pipeline, counter: &AtomicU64, instance_id: &str) {
    let before = counter.load(Ordering::Relaxed);
    std::thread::sleep(WINDOW);
    let received = counter.load(Ordering::Relaxed) - before;
    assert!(
        received >= MIN_IN_WINDOW,
        "the counting leg received {received} buffers in {WINDOW:?} after the recording branch failed; \
         the source should have kept running (at least {MIN_IN_WINDOW})"
    );

    let bus = pipeline.bus().expect("pipeline bus");
    while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
        if let gst::MessageView::Error(err) = msg.view() {
            let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
            assert!(
                src.starts_with(&format!("{instance_id}:")),
                "{src} posted an error although only the recording branch failed: {} ({:?})",
                err.error(),
                err.debug()
            );
        }
    }
}

/// Run `refusal` through a recorder in `ts_passthrough` mode and check the
/// source keeps running and the branch is dropped after the first refusal.
fn run_ts_passthrough_refusing(instance_id: &str, refusal: gst::FlowError) {
    if !plugins_ready() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let pipeline = gst::Pipeline::new();
    let rec = add_recorder(
        &pipeline,
        instance_id,
        tmp.path(),
        &[("container", PropertyValue::String("ts_passthrough".into()))],
    );
    let (tee, counter) = source_with_counting_leg(&pipeline);
    tee.link(&rec.input("ts_input"))
        .expect("link tee to recorder");
    rec.run_setups();
    let calls = refuse_at_sink(&pipeline, instance_id, refusal);

    let running = Running(pipeline.clone());
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    wait_until("the recording branch to refuse a buffer", || {
        calls.load(Ordering::SeqCst) >= 1
    });

    assert_source_kept_running(&pipeline, &counter, instance_id);

    // After the first refusal the branch drops its input: no more buffers go
    // into the failed branch.
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the branch kept receiving buffers after it had failed"
    );
    drop(running);
}

/// The branch answers `ERROR`, as a file sink or a muxer does.
#[test]
fn an_error_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_error", gst::FlowError::Error);
}

/// The branch answers `NOT_NEGOTIATED`.
#[test]
fn not_negotiated_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_nonneg", gst::FlowError::NotNegotiated);
}

/// A buffer with no PTS into an mp4 recording, the trigger of #759.
///
/// The recorder's muxer-intake probe drops such a buffer before `mp4mux` sees
/// it, so this passes with or without the boundary. It pins the end-to-end
/// claim: whatever the cause, the source goes on.
#[test]
fn a_buffer_without_pts_into_mp4_does_not_stop_the_source() {
    if !plugins_ready() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let pipeline = gst::Pipeline::new();
    let rec = add_mp4_recorder(&pipeline, "rec_guard_nopts", tmp.path(), 1, 0);
    let (tee, counter) = source_with_counting_leg(&pipeline);
    tee.link(&rec.input("video_input_0"))
        .expect("link tee to recorder");
    rec.run_setups();

    // Strip the PTS of one buffer, after the recording has started.
    let stripped = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&stripped);
    tee.static_pad("sink").expect("tee sink pad").add_probe(
        gst::PadProbeType::BUFFER,
        move |_pad, info| {
            if seen.fetch_add(1, Ordering::Relaxed) == 45 {
                if let Some(gst::PadProbeData::Buffer(buffer)) = info.data.as_mut() {
                    buffer.make_mut().set_pts(gst::ClockTime::NONE);
                }
            }
            gst::PadProbeReturn::Ok
        },
    );

    let _running = Running(pipeline.clone());
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    wait_until("the buffer without PTS to pass", || {
        stripped.load(Ordering::Relaxed) > 46
    });

    assert_source_kept_running(&pipeline, &counter, "rec_guard_nopts");
}
