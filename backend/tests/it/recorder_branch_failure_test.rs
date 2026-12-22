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
//! The EOS and NOT_LINKED tests fail through the branch-dropped check instead.
//! The unit tests in `branch_guard.rs` pin the return mapping, including when
//! `FLUSHING` is passed upstream.
//!
//! `FLUSHING` (#1353) is injected like the other returns. Two more tests make a
//! real failure, two Recorders on one source of which one writes into a folder
//! that does not exist. In CI the failing input of the mp4 case got `FLUSHING`
//! from its branch, and that of the TS case `ERROR`. Both report the pipeline,
//! its elements and its state changes to stderr.
//!
//! TAMS Output is guarded the same way (#1354):
//! `an_error_from_the_tams_branch_does_not_stop_the_source` builds it through the
//! real `TamsOutputBuilder` and refuses at its `appsink`. It fails with the
//! boundary removed (the TAMS input built as a plain `identity` instead of
//! `branch_guard_input`).
//!
//! Live Recorder is guarded the same way (#1355):
//! `a_live_recorder_track_failure_does_not_stop_the_source_*` build it through
//! the real `LiveRecorderBuilder` and refuse at a track's own `queue`. They fail
//! with the boundary removed (`build_track` making the track input a plain
//! `identity` instead of `branch_guard_input`).
//!
//! `a_buffer_without_pts_into_mp4_does_not_stop_the_source` is the exception:
//! the recorder's muxer-intake probe already drops a buffer without PTS, so it
//! passes with or without the boundary and guards the end-to-end claim only.

use crate::recorder::{self, *};

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use strom::blocks::builtin::live_recorder::LiveRecorderBuilder;
use strom::blocks::builtin::tams_output::{segment_dir, TamsOutputBuilder};
use strom::blocks::BlockBuilder;
use strom::gst::pipeline::set_pipeline_null;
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

/// How long teardown waits for the pipeline to reach NULL.
const TEARDOWN: Duration = Duration::from_secs(10);

/// Whether the pipeline and every element in it are in NULL.
fn all_null(pipeline: &gst::Pipeline) -> bool {
    pipeline.current_state() == gst::State::Null
        && pipeline
            .iterate_recurse()
            .into_iter()
            .flatten()
            .all(|element| element.current_state() == gst::State::Null)
}

/// Take `pipeline` to NULL within `TEARDOWN`. It is never disposed above NULL,
/// which crashes the test binary and every test still to run in it.
///
/// A failed branch can make the pipeline's own state change fail part way, so
/// each element is then set to NULL by itself. If that does not get there
/// either, a reference is leaked.
fn tear_down(pipeline: &gst::Pipeline) {
    let (done, result) = std::sync::mpsc::channel();
    let stopping = pipeline.clone();
    std::thread::spawn(move || {
        let changed = stopping.set_state(gst::State::Null).is_ok();
        if !(changed && all_null(&stopping)) {
            let elements: Vec<gst::Element> =
                stopping.iterate_recurse().into_iter().flatten().collect();
            for element in elements {
                let _ = element.set_state(gst::State::Null);
            }
            let _ = stopping.set_state(gst::State::Null);
        }
        let _ = done.send(all_null(&stopping));
    });
    if !matches!(result.recv_timeout(TEARDOWN), Ok(true)) {
        let _ = writeln!(
            std::io::stderr(),
            "teardown: {} did not reach NULL (it is {:?}), leaking it",
            pipeline.name(),
            pipeline.current_state()
        );
        // DIAGNOSTIC (#1353): which elements stayed above NULL.
        for element in pipeline.iterate_recurse().into_iter().flatten() {
            if element.current_state() != gst::State::Null {
                let mut line = String::new();
                describe_element(&element, &mut line);
                let _ = write!(std::io::stderr(), "{line}");
            }
        }
        std::mem::forget(pipeline.clone());
    }
}

/// Tears the pipeline down when the test ends, also when an assertion fails.
struct Running(gst::Pipeline);

impl Running {
    /// Set the pipeline to NULL, as a flow stop does, under a deadline: a
    /// failed recording branch must not be able to hang the test.
    fn stop(&self) -> Result<(), String> {
        let (done, result) = std::sync::mpsc::channel();
        let pipeline = self.0.clone();
        std::thread::spawn(move || {
            let _ = done.send(set_pipeline_null(&pipeline));
        });
        match result.recv_timeout(DEADLINE) {
            Ok(changed) => changed.map_err(|e| format!("stopping the flow failed: {e}")),
            Err(_) => Err(format!(
                "set_state(NULL) did not return within {DEADLINE:?}"
            )),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        tear_down(&self.0);
    }
}

/// A live H.264 source into a `tee`, with a counting `appsink` on one leg.
/// Returns the tee, for the caller to link the recorder on, and the count.
fn source_with_counting_leg(pipeline: &gst::Pipeline) -> (gst::Element, Arc<AtomicU64>) {
    let encoder = video_source(pipeline, -1, true);
    counting_leg(pipeline, &encoder)
}

/// Element name of the counting `appsink`.
const COUNTING_LEG: &str = "counting_leg";

/// `encoder` into a `tee`, with a counting `appsink` on one leg.
fn counting_leg(
    pipeline: &gst::Pipeline,
    encoder: &gst::Element,
) -> (gst::Element, Arc<AtomicU64>) {
    let tee = gst::ElementFactory::make("tee")
        .property("allow-not-linked", true)
        .build()
        .expect("tee");

    let counter = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&counter);
    let appsink = gst_app::AppSink::builder().build();
    appsink.set_property("name", COUNTING_LEG);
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

/// Wait up to `DEADLINE` for `done`. `false` on timeout.
fn poll(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn wait_until(what: &str, done: impl FnMut() -> bool) {
    assert!(poll(done), "timed out waiting for {what}");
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

/// The branch answers `EOS`, as a sink that has finished does.
///
/// Without the boundary the tee may or may not carry this back to the source,
/// so the source check alone could pass. The check that the branch is dropped
/// after the first refusal fails without it: a plain `identity` forwards every
/// buffer to the refusing sink.
#[test]
fn eos_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_eos", gst::FlowError::Eos);
}

/// The branch answers `NOT_LINKED`. The tee tolerates it for its own legs, so
/// the source would run either way; the branch-dropped check is what fails
/// without the boundary.
#[test]
fn not_linked_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_notlinked", gst::FlowError::NotLinked);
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

/// The branch answers `FLUSHING` with nothing flushing or stopping, as a sink
/// that failed to start does. This is also Live Recorder's TS mode.
#[test]
fn flushing_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_flushing", gst::FlowError::Flushing);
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

/// Which input of an mp4 recorder is under test.
#[derive(Clone, Copy)]
enum Track {
    Video,
    Audio,
}

/// Fail the branch behind the recorder's `video_input_0` or `audio_input_0`
/// and check the source keeps running.
///
/// The failure is injected at the sink pad of the track's own queue, which the
/// recorder builds when the first caps arrive. The refusal goes back through
/// the parser to the input (the branch guard), as a muxer's refusal would on
/// its way back through the queue. A recorder with only the track under test
/// is used, so nothing else can be the reason the source stops.
///
/// Without the boundary at that input (a plain `identity`) the refusal goes
/// straight to the tee and the source stops, or on the audio path the buffers
/// keep going into the failed branch: the counting leg falls short, or the
/// branch-dropped count keeps growing.
fn run_mp4_track_refusing(instance_id: &str, track: Track, refusal: gst::FlowError) {
    if !plugins_ready() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let pipeline = gst::Pipeline::new();
    let (rec, source, input, queue_name) = match track {
        Track::Video => (
            add_mp4_recorder(&pipeline, instance_id, tmp.path(), 1, 0),
            video_source(&pipeline, -1, true),
            "video_input_0",
            format!("{instance_id}:video_0_queue"),
        ),
        Track::Audio => (
            add_mp4_recorder(&pipeline, instance_id, tmp.path(), 0, 1),
            audio_source(&pipeline, -1, true),
            "audio_input_0",
            format!("{instance_id}:audio_0_queue"),
        ),
    };
    let (tee, counter) = counting_leg(&pipeline, &source);
    tee.link(&rec.input(input)).expect("link tee to recorder");
    rec.run_setups();

    let running = Running(pipeline.clone());
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");

    // The queue exists once the track's caps have been seen.
    let mut queue = None;
    wait_until("the recorder to build the track's queue", || {
        queue = pipeline.by_name(&queue_name);
        queue.is_some()
    });
    let calls = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&calls);
    queue
        .expect("queue found")
        .static_pad("sink")
        .expect("queue sink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = info.data.take();
            info.flow_res = Err(refusal);
            gst::PadProbeReturn::Handled
        });
    wait_until("the recording branch to refuse a buffer", || {
        calls.load(Ordering::SeqCst) >= 1
    });

    // Let anything already in flight in the failed branch settle, then count.
    std::thread::sleep(Duration::from_millis(300));
    let settled = calls.load(Ordering::SeqCst);

    assert_source_kept_running(&pipeline, &counter, instance_id);

    // After the first refusal the guard drops its input, so nothing more
    // reaches the failed branch. This is what pins the call site: a plain
    // `identity` forwards every buffer to the refusing queue, and the count
    // keeps growing even where the parser in front of it keeps the source
    // alive (the audio path did, on a revert).
    assert_eq!(
        calls.load(Ordering::SeqCst),
        settled,
        "the {instance_id} branch kept receiving buffers after it had failed"
    );
    drop(running);
}

/// The video input: the branch behind `video_input_0` answers `ERROR`.
#[test]
fn an_error_in_the_video_branch_does_not_stop_the_source() {
    run_mp4_track_refusing("rec_guard_video", Track::Video, gst::FlowError::Error);
}

/// The audio input: the branch behind `audio_input_0` answers `ERROR`.
#[test]
fn an_error_in_the_audio_branch_does_not_stop_the_source() {
    run_mp4_track_refusing("rec_guard_audio", Track::Audio, gst::FlowError::Error);
}

/// The video input: the branch behind `video_input_0` answers `FLUSHING`.
#[test]
fn flushing_in_the_video_branch_does_not_stop_the_source() {
    run_mp4_track_refusing("rec_guard_vflush", Track::Video, gst::FlowError::Flushing);
}

/// The audio input: the branch behind `audio_input_0` answers `FLUSHING`.
#[test]
fn flushing_in_the_audio_branch_does_not_stop_the_source() {
    run_mp4_track_refusing("rec_guard_aflush", Track::Audio, gst::FlowError::Flushing);
}

/// Whether `object` is `ancestor` or inside it.
fn is_within(object: &gst::Object, ancestor: &gst::Element) -> bool {
    let ancestor: &gst::Object = ancestor.upcast_ref();
    let mut next = Some(object.clone());
    while let Some(current) = next {
        if &current == ancestor {
            return true;
        }
        next = current.parent();
    }
    false
}

/// Fail on an error from anywhere but the failing recorder.
fn assert_only_errors_from(messages: &[gst::Message], instance_id: &str, sink: &gst::Element) {
    for msg in messages {
        if let gst::MessageView::Error(err) = msg.view() {
            let ours = msg.src().is_some_and(|src| {
                src.name().starts_with(&format!("{instance_id}:")) || is_within(src, sink)
            });
            assert!(
                ours,
                "an element outside the failing recorder posted an error: {} ({:?})",
                err.error(),
                err.debug()
            );
        }
    }
}

/// DIAGNOSTIC (#1353): one element of the failing branch, as it is now.
fn describe_element(element: &gst::Element, report: &mut String) {
    let factory = element.factory().map(|f| f.name().to_string());
    report.push_str(&format!(
        "  {} ({}) state {:?} pending {:?} locked {}",
        element.name(),
        factory.unwrap_or_default(),
        element.current_state(),
        element.pending_state(),
        element.is_locked_state(),
    ));
    let has_level = element
        .find_property("current-level-buffers")
        .is_some_and(|p| p.flags().contains(gst::glib::ParamFlags::READABLE));
    if has_level {
        // A `guint` on a queue, a `guint64` on an appsink: print the value
        // without asking for a type, since a wrong one panics.
        let level = element.property_value("current-level-buffers");
        report.push_str(&format!(" queued buffers {level:?}"));
    }
    for pad in element.pads() {
        report.push_str(&format!(
            " | pad {} linked {} last flow {:?} task {:?} flags {:?}",
            pad.name(),
            pad.is_linked(),
            pad.last_flow_result(),
            pad.task_state(),
            pad.pad_flags(),
        ));
    }
    report.push('\n');
}

/// DIAGNOSTIC (#1353): what the two-Recorder tests saw. It reads the buffer
/// counts, the pipeline and every element directly in it, the chain from the
/// failing input on, the sink's children, the bus with its state changes in
/// order, and the folders. Remove it once a CI run has named the cause.
///
/// A pad that was never activated reports `Flushing` as its last flow, so that
/// value on a pad with the `FLUSHING` flag is not a return anything gave.
struct Diagnostics<'a> {
    pipeline: &'a gst::Pipeline,
    input: &'a gst::Element,
    sink: &'a gst::Element,
    media_root: &'a std::path::Path,
    good_id: &'a str,
    /// Every bus message seen so far, in order.
    bus: Vec<gst::Message>,
}

impl Diagnostics<'_> {
    /// Write the report to stderr itself, past the test harness's capture, so
    /// it is in the log even if the process dies before the harness prints.
    /// `first` and `second` are the counts at the start and end of a window.
    fn write(&mut self, stage: &str, first: [u64; 4], second: [u64; 4]) {
        let _ = writeln!(std::io::stderr(), "=== #1353 diagnostic: {stage}");
        let bus = self.pipeline.bus().expect("pipeline bus");
        while let Some(msg) = bus.pop() {
            self.bus.push(msg);
        }
        let report = self.describe(first, second);
        let _ = writeln!(std::io::stderr(), "{report}=== end of diagnostic: {stage}");
    }

    fn describe(&self, first: [u64; 4], second: [u64; 4]) -> String {
        let Self {
            pipeline,
            input,
            sink,
            media_root,
            good_id,
            ..
        } = *self;
        let mut report = format!(
            "buffers (at the input, pushed by it into the branch, into the sink, at the \
             counting leg): {first:?}, later {second:?}\n"
        );
        report.push_str(&format!(
            "pipeline (result, current, pending): {:?}\n",
            pipeline.state(gst::ClockTime::ZERO)
        ));
        report.push_str("elements directly in the pipeline:\n");
        for element in pipeline.iterate_elements().into_iter().flatten() {
            describe_element(&element, &mut report);
        }

        report.push_str("branch, from the input on:\n");
        let mut next = Some((*input).clone());
        for _ in 0..8 {
            let Some(element) = next.take() else {
                break;
            };
            describe_element(&element, &mut report);
            if element == *sink {
                break;
            }
            next = element
                .static_pad("src")
                .and_then(|pad| pad.peer())
                .and_then(|peer| peer.parent_element());
        }
        report.push_str("failing recorder's sink, and its children:\n");
        describe_element(sink, &mut report);
        if let Some(bin) = sink.downcast_ref::<gst::Bin>() {
            for child in bin.iterate_recurse().into_iter().flatten() {
                describe_element(&child, &mut report);
            }
        }

        report.push_str("bus, in order:\n");
        for msg in &self.bus {
            let src = msg.src().map(|s| s.name().to_string()).unwrap_or_default();
            let what = match msg.view() {
                gst::MessageView::Error(e) => format!("error: {} ({:?})", e.error(), e.debug()),
                gst::MessageView::Warning(w) => {
                    format!("warning: {} ({:?})", w.error(), w.debug())
                }
                gst::MessageView::StateChanged(c) => format!(
                    "state {:?} -> {:?}, pending {:?}",
                    c.old(),
                    c.current(),
                    c.pending()
                ),
                gst::MessageView::AsyncStart(_) => "async-start".to_string(),
                gst::MessageView::AsyncDone(_) => "async-done".to_string(),
                _ => continue,
            };
            report.push_str(&format!("  {src}: {what}\n"));
        }

        let folder = media_root.join("recordings").join("no_such_folder");
        let files: Vec<PathBuf> = std::fs::read_dir(&folder)
            .map(|dir| dir.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        report.push_str(&format!(
            "the missing folder exists now: {}, files in it: {files:?}\n",
            folder.exists()
        ));
        let good = recordings(media_root, good_id);
        report.push_str(&format!(
            "the other recorder: {} files, {} bytes\n",
            good.len(),
            total_bytes(&good)
        ));
        report
    }
}

/// One live H.264 source into two real Recorders, and the counting leg. The
/// first writes mp4 files of one second. The second, in `bad_container`, has a
/// filename prefix in a folder that does not exist, so its file sink cannot
/// open. Returns the flow return the second recorder's input got from its
/// branch.
fn run_two_recorders_one_unwritable(
    good_id: &str,
    bad_id: &str,
    bad_container: &str,
    bad_input: &str,
    bad_sink: &str,
) -> Option<Result<gst::FlowSuccess, gst::FlowError>> {
    if !plugins_ready() {
        return None;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let pipeline = gst::Pipeline::new();
    let good = add_recorder(
        &pipeline,
        good_id,
        tmp.path(),
        &[
            ("container", PropertyValue::String("mp4".into())),
            ("num_video_tracks", PropertyValue::UInt(1)),
            ("num_audio_tracks", PropertyValue::UInt(0)),
            ("max_size_time_secs", PropertyValue::UInt(1)),
        ],
    );
    let bad = add_recorder(
        &pipeline,
        bad_id,
        tmp.path(),
        &[
            ("container", PropertyValue::String(bad_container.into())),
            ("num_video_tracks", PropertyValue::UInt(1)),
            ("num_audio_tracks", PropertyValue::UInt(0)),
            (
                "filename_prefix",
                PropertyValue::String("no_such_folder/rec".into()),
            ),
        ],
    );
    let (tee, counter) = source_with_counting_leg(&pipeline);
    tee.link(&good.input("video_input_0"))
        .expect("link tee to the good recorder");
    let input = bad.input(bad_input);
    tee.link(&input).expect("link tee to the failing recorder");
    good.run_setups();
    bad.run_setups();

    // What the input pushes into its branch. Test-only, so SeqCst.
    let input_src = input.static_pad("src").expect("input src pad");
    let pushed = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&pushed);
    input_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
        seen.fetch_add(1, Ordering::SeqCst);
        gst::PadProbeReturn::Ok
    });
    let sink = pipeline
        .by_name(&format!("{bad_id}:{bad_sink}"))
        .expect("failing recorder has its sink");
    // DIAGNOSTIC (#1353): what reaches the input and the sink. Test-only, so
    // SeqCst.
    let arrived = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&arrived);
    input.static_pad("sink").expect("input sink pad").add_probe(
        gst::PadProbeType::BUFFER,
        move |_pad, _info| {
            seen.fetch_add(1, Ordering::SeqCst);
            gst::PadProbeReturn::Ok
        },
    );
    let into_sink = Arc::new(AtomicU64::new(0));
    for pad in sink.sink_pads() {
        let seen = Arc::clone(&into_sink);
        pad.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
            seen.fetch_add(1, Ordering::SeqCst);
            gst::PadProbeReturn::Ok
        });
    }

    // The counting leg is there to count, so it does not preroll. Inferred from
    // CI, not measured: prerolling, it holds the one source thread, and the TS
    // recorder's `multifilesink`, brought in on the first caps, then waits for a
    // buffer that thread cannot deliver.
    pipeline
        .by_name(COUNTING_LEG)
        .expect("counting leg")
        .set_property("async", false);

    let counts = || {
        [
            arrived.load(Ordering::SeqCst),
            pushed.load(Ordering::SeqCst),
            into_sink.load(Ordering::SeqCst),
            counter.load(Ordering::Relaxed),
        ]
    };
    let mut diagnostics = Diagnostics {
        pipeline: &pipeline,
        input: &input,
        sink: &sink,
        media_root: tmp.path(),
        good_id,
        bus: Vec::new(),
    };
    // Every assertion below comes after a report, see `Diagnostics::write`.
    let running = Running(pipeline.clone());
    let started = pipeline.set_state(gst::State::Playing);
    if started.is_err() {
        diagnostics.write(&format!("PLAYING: {started:?}"), counts(), counts());
    }
    started.expect("pipeline accepts PLAYING");
    let refused =
        poll(|| pushed.load(Ordering::SeqCst) >= 1 && input_src.last_flow_result().is_err());
    if !refused {
        let first = counts();
        std::thread::sleep(WINDOW);
        diagnostics.write("no refusal at the failing input", first, counts());
    }
    assert!(
        refused,
        "timed out waiting for the unwritable branch to refuse a buffer"
    );
    let refusal = input_src.last_flow_result();
    crate::common::skip_notice(&format!(
        "{bad_id}: the recording branch returned {refusal:?}"
    ));

    // (a) The source keeps pushing.
    std::thread::sleep(Duration::from_millis(300));
    let settled = pushed.load(Ordering::SeqCst);
    let first = counts();
    let files_before = recordings(tmp.path(), good_id).len();
    std::thread::sleep(WINDOW);
    let second = counts();
    let received = second[3] - first[3];
    diagnostics.write(
        &format!(
            "refusal {refusal:?}, {received} buffers at the counting leg in {WINDOW:?}, \
             the other recorder had {files_before} files before"
        ),
        first,
        second,
    );
    assert!(
        received >= MIN_IN_WINDOW,
        "the counting leg received {received} buffers in {WINDOW:?} after the file error \
         (the branch returned {refusal:?}); at least {MIN_IN_WINDOW} expected"
    );

    // (b) The other recorder goes on to new fragments, with data in them.
    let rotated = poll(|| recordings(tmp.path(), good_id).len() >= files_before + 2);
    diagnostics.write(
        &format!("the other recorder opened two more files: {rotated}"),
        second,
        counts(),
    );
    assert!(
        rotated,
        "timed out waiting for the other recorder to open two more files"
    );
    assert!(total_bytes(&recordings(tmp.path(), good_id)) > 0);

    // (c) The failed input is latched: nothing more goes into its branch.
    assert_eq!(
        pushed.load(Ordering::SeqCst),
        settled,
        "the failed input kept pushing into its branch"
    );
    assert_only_errors_from(&diagnostics.bus, bad_id, &sink);

    let stopped = running.stop();
    if let Err(error) = &stopped {
        diagnostics.write(error, counts(), counts());
    }
    stopped.expect("stopping the flow after the failure");
    assert!(all_null(&pipeline), "the stop left elements above NULL");
    Some(refusal)
}

/// The beta failure of #1353: an mp4 Recorder that cannot open its file.
#[test]
fn an_mp4_recorder_that_cannot_open_its_file_does_not_stop_the_others() {
    if let Some(refusal) = run_two_recorders_one_unwritable(
        "rec_two_good",
        "rec_two_bad",
        "mp4",
        "video_input_0",
        "splitmuxsink",
    ) {
        assert_eq!(refusal, Err(gst::FlowError::Flushing));
    }
}

/// The same with `ts_passthrough`, Live Recorder's TS mode, as the failing
/// branch. It asserts no particular return. The injected `FLUSHING` test guards
/// this input against passing `FLUSHING` upstream.
#[test]
fn a_ts_recorder_that_cannot_open_its_file_does_not_stop_the_others() {
    run_two_recorders_one_unwritable(
        "rec_twots_good",
        "rec_twots_bad",
        "ts_passthrough",
        "ts_input",
        "multifilesink",
    );
}

/// Stopping a healthy flow with two Recorders: both have written, neither input
/// has had a refusal when the stop begins, and the stop succeeds. That the
/// guard does not latch on the `FLUSHING` a stop can cause is pinned by
/// `a_recording_guard_passes_flushing_while_its_pipeline_stops`.
#[test]
fn a_healthy_two_recorder_flow_stops_cleanly() {
    if !plugins_ready() {
        return;
    }
    let tmp = tempfile::tempdir().expect("tempdir");
    let pipeline = gst::Pipeline::new();
    let first = add_mp4_recorder(&pipeline, "rec_stop_a", tmp.path(), 1, 0);
    let second = add_mp4_recorder(&pipeline, "rec_stop_b", tmp.path(), 1, 0);
    let (tee, counter) = source_with_counting_leg(&pipeline);
    for recorder in [&first, &second] {
        tee.link(&recorder.input("video_input_0"))
            .expect("link tee to recorder");
        recorder.run_setups();
    }

    let running = Running(pipeline.clone());
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    wait_until("both recorders to write", || {
        counter.load(Ordering::Relaxed) > 60
            && total_bytes(&recordings(tmp.path(), "rec_stop_a")) > 0
            && total_bytes(&recordings(tmp.path(), "rec_stop_b")) > 0
    });
    for recorder in [&first, &second] {
        let src = recorder.input("video_input_0").static_pad("src").unwrap();
        assert_eq!(src.last_flow_result(), Ok(gst::FlowSuccess::Ok));
    }
    running.stop().expect("stopping a healthy flow");
}

/// Nothing listens here. The test never runs the block's setup hooks, so no
/// upload is tried.
const UNREACHABLE_GATEWAY: &str = "http://127.0.0.1:9";

/// Removes the TAMS Output's segment directory when the test ends.
struct SegmentDirCleanup(PathBuf);

impl Drop for SegmentDirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// TAMS Output: the branch behind `video_input_0` answers `ERROR`.
///
/// The block is built through the real `TamsOutputBuilder` (MPEG-TS, one video
/// track) and fed from a live H.264 source through a `tee`, with the counting
/// `appsink` on the other leg. The failure is injected at the block's own video
/// `appsink`, which the segmenter would otherwise drain: a BUFFER probe on its
/// sink pad takes each buffer and answers `ERROR`, so the refusal goes back
/// through the `h264parse` the block inserts, to the input element, as a failing
/// segmenter or muxer would. The setup hooks are not run: the segmenter and the
/// uploader are not what is under test, and the probe stands where they take
/// the buffers.
///
/// With the input a plain `identity` (the boundary removed) the refusal goes
/// straight to the tee and stops the source, or the buffers keep going into the
/// failed branch: the counting leg falls short, or the branch-dropped count
/// keeps growing.
#[test]
fn an_error_from_the_tams_branch_does_not_stop_the_source() {
    if !crate::common::plugins_available(&[
        "tee",
        "appsink",
        "capsfilter",
        "videotestsrc",
        "x264enc",
        "h264parse",
        "mpegtsmux",
    ]) {
        return;
    }
    let instance_id = format!("tams_guard_{}", uuid::Uuid::new_v4().simple());
    let _cleanup = SegmentDirCleanup(segment_dir(UNREACHABLE_GATEWAY, &instance_id, "mux"));

    let properties: HashMap<String, PropertyValue> = [
        (
            "gateway_url".to_string(),
            PropertyValue::String(UNREACHABLE_GATEWAY.into()),
        ),
        (
            "container".to_string(),
            PropertyValue::String("mpegts".into()),
        ),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
        ("num_audio_tracks".to_string(), PropertyValue::UInt(0)),
    ]
    .into_iter()
    .collect();

    let pipeline = gst::Pipeline::new();
    let ctx = crate::common::block::context();
    let built = TamsOutputBuilder
        .build(&instance_id, &properties, &ctx)
        .expect("TAMS Output block builds");
    let elements = crate::common::block::install(&pipeline, &built);
    let input = elements
        .get(&format!("{instance_id}:video_input_0"))
        .expect("TAMS Output has a video input")
        .clone();
    let sink = elements
        .get(&format!("{instance_id}:mux_video_sink"))
        .expect("TAMS Output has a video appsink")
        .clone();

    let (tee, counter) = source_with_counting_leg(&pipeline);
    tee.link(&input).expect("link tee to TAMS Output");

    // The BUFFER probe takes the buffer and answers `Handled` with `ERROR`: the
    // push into the sink fails as if the sink itself had refused it. Test-only,
    // so the probe may count with SeqCst.
    let calls = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&calls);
    sink.static_pad("sink")
        .expect("appsink sink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_pad, info| {
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = info.data.take();
            info.flow_res = Err(gst::FlowError::Error);
            gst::PadProbeReturn::Handled
        });

    let running = Running(pipeline.clone());
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    wait_until("the TAMS branch to refuse a buffer", || {
        calls.load(Ordering::SeqCst) >= 1
    });

    // Let anything already in flight in the failed branch settle, then count.
    std::thread::sleep(Duration::from_millis(300));
    let settled = calls.load(Ordering::SeqCst);

    assert_source_kept_running(&pipeline, &counter, &instance_id);

    // After the first refusal the guard drops its input, so nothing more
    // reaches the failed branch. A plain `identity` forwards every buffer.
    assert_eq!(
        calls.load(Ordering::SeqCst),
        settled,
        "the TAMS branch kept receiving buffers after it had failed"
    );
    drop(running);
}

/// Elements the Live Recorder case needs. The block's muxer is a static plugin,
/// so this is checked after `block::context()` has registered them. Missing
/// elements fail the test, as in `live_recorder_test`: a skip would let the
/// guard go untested on an image that lacks them.
const LIVE_RECORDER_REQUIRED: &[&str] = &[
    "isofmp4mux",
    "x264enc",
    "h264parse",
    "avenc_aac",
    "aacparse",
    "videotestsrc",
    "audiotestsrc",
    "audioconvert",
    "audioresample",
    "queue",
    "tee",
    "appsink",
    "capsfilter",
];

/// Live Recorder: the branch behind a track's input answers `refusal`.
///
/// The block is built through the real `LiveRecorderBuilder` (mp4, one track of
/// the kind under test) and fed from a live encoder through a `tee`, with the
/// counting `appsink` on the other leg. The failure is injected at the sink pad
/// of the track's own `queue`, in front of the muxer: the refusal goes back
/// through the parser to the track input, as a muxer's would on its way back
/// through the queue.
///
/// With the track input a plain `identity` (the boundary removed) the refusal
/// goes straight to the tee and stops the source, or the buffers keep going
/// into the failed branch: the counting leg falls short, or the branch-dropped
/// count keeps growing.
fn run_live_recorder_track_refusing(instance_id: &str, track: Track, refusal: gst::FlowError) {
    let ctx = crate::common::block::context();
    crate::common::require_elements(LIVE_RECORDER_REQUIRED);

    let tmp = tempfile::tempdir().expect("tempdir");
    let (num_video, num_audio, input_id, queue_id) = match track {
        Track::Video => (1u64, 0u64, "video_input_0", "video_0_queue"),
        Track::Audio => (0u64, 1u64, "audio_input_0", "audio_0_queue"),
    };
    let properties: HashMap<String, PropertyValue> = [
        ("num_video_tracks", PropertyValue::UInt(num_video)),
        ("num_audio_tracks", PropertyValue::UInt(num_audio)),
        ("output_dir", PropertyValue::String("recordings".into())),
        (
            "filename_prefix",
            PropertyValue::String(instance_id.to_string()),
        ),
        (
            "_media_path",
            PropertyValue::String(tmp.path().to_string_lossy().to_string()),
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();

    let pipeline = gst::Pipeline::new();
    let built = LiveRecorderBuilder
        .build(instance_id, &properties, &ctx)
        .expect("Live Recorder builds");
    let elements = crate::common::block::install(&pipeline, &built);
    let input = elements
        .get(&format!("{instance_id}:{input_id}"))
        .expect("Live Recorder has the track input")
        .clone();
    let queue = elements
        .get(&format!("{instance_id}:{queue_id}"))
        .expect("Live Recorder has the track queue")
        .clone();

    let source = match track {
        Track::Video => video_source(&pipeline, -1, true),
        Track::Audio => audio_source(&pipeline, -1, true),
    };
    let (tee, counter) = counting_leg(&pipeline, &source);
    tee.link(&input).expect("link tee to Live Recorder");
    crate::common::block::run_setups(&ctx);

    // The BUFFER probe takes the buffer and answers `Handled` with `refusal`:
    // the push into the queue fails as if the branch itself had refused it.
    // Test-only, so the probe may count with SeqCst.
    let calls = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&calls);
    queue.static_pad("sink").expect("queue sink pad").add_probe(
        gst::PadProbeType::BUFFER,
        move |_pad, info| {
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = info.data.take();
            info.flow_res = Err(refusal);
            gst::PadProbeReturn::Handled
        },
    );

    let running = Running(pipeline.clone());
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    wait_until("the Live Recorder branch to refuse a buffer", || {
        calls.load(Ordering::SeqCst) >= 1
    });

    // Let anything already in flight in the failed branch settle, then count.
    std::thread::sleep(Duration::from_millis(300));
    let settled = calls.load(Ordering::SeqCst);

    assert_source_kept_running(&pipeline, &counter, instance_id);

    // After the first refusal the guard drops its input, so nothing more
    // reaches the failed branch. A plain `identity` forwards every buffer.
    assert_eq!(
        calls.load(Ordering::SeqCst),
        settled,
        "the Live Recorder {instance_id} branch kept receiving buffers after it had failed"
    );
    drop(running);
}

/// The video track's branch answers `FLUSHING`, outside a flush or a stop.
#[test]
fn a_live_recorder_track_failure_does_not_stop_the_source_flushing() {
    run_live_recorder_track_refusing(
        "lrec_guard_flushing",
        Track::Video,
        gst::FlowError::Flushing,
    );
}

/// The video track's branch answers `ERROR`, as a muxer refusing a buffer does.
#[test]
fn a_live_recorder_track_failure_does_not_stop_the_source_error() {
    run_live_recorder_track_refusing("lrec_guard_error", Track::Video, gst::FlowError::Error);
}

/// The video track's branch answers `NOT_NEGOTIATED`.
#[test]
fn a_live_recorder_track_failure_does_not_stop_the_source_not_negotiated() {
    run_live_recorder_track_refusing(
        "lrec_guard_nonneg",
        Track::Video,
        gst::FlowError::NotNegotiated,
    );
}

/// The audio track's branch answers `ERROR`. The parser in front of the queue
/// can keep the source alive without the boundary, so the branch-dropped check
/// is what pins the call site here.
#[test]
fn a_live_recorder_audio_track_failure_does_not_stop_the_source() {
    run_live_recorder_track_refusing("lrec_guard_audio", Track::Audio, gst::FlowError::Error);
}
