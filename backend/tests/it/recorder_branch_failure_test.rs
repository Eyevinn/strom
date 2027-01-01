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
//! from its branch, and that of the TS case `ERROR`.
//! `a_flow_with_an_unwritable_recorder_stops` makes the same failure in a flow
//! run by `PipelineManager`, and stops it as a flow stop does.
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
//! `a_contained_recording_failure_is_reported_in_block_health` (#962) checks
//! what the operator is told: the block reads `failed` in block health.
//!
//! `a_buffer_without_pts_into_mp4_does_not_stop_the_source` is the exception:
//! the recorder's muxer-intake probe already drops a buffer without PTS, so it
//! passes with or without the boundary and guards the end-to-end claim only.

use crate::common::bounded::{run_bounded, Progress};
use crate::recorder::{self, *};
use crate::recorder_test::unfed_track::stream_kinds;
use crate::vision_mixer_input_format::{elem, link};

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
use strom::blocks::builtin::recorder::RecorderBuilder;
use strom::blocks::builtin::tams_output::{segment_dir, TamsOutputBuilder};
use strom::blocks::BlockBuilder;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::set_pipeline_null;
use strom_types::block::{BlockInstance, Position};
use strom_types::flow::{BlockHealth, BlockHealthStatus};
use strom_types::{Flow, PipelineState, PropertyValue, StromEvent};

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
        for element in pipeline.iterate_recurse().into_iter().flatten() {
            if element.current_state() != gst::State::Null {
                let _ = writeln!(
                    std::io::stderr(),
                    "  {} is {:?}, pending {:?}",
                    element.name(),
                    element.current_state(),
                    element.pending_state()
                );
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
#[serial_test::serial(gl)]
fn eos_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_eos", gst::FlowError::Eos);
}

/// The branch answers `NOT_LINKED`. The tee tolerates it for its own legs, so
/// the source would run either way; the branch-dropped check is what fails
/// without the boundary.
#[test]
#[serial_test::serial(gl)]
fn not_linked_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_notlinked", gst::FlowError::NotLinked);
}

/// The branch answers `ERROR`, as a file sink or a muxer does.
#[test]
#[serial_test::serial(gl)]
fn an_error_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_error", gst::FlowError::Error);
}

/// The branch answers `NOT_NEGOTIATED`.
#[test]
#[serial_test::serial(gl)]
fn not_negotiated_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_nonneg", gst::FlowError::NotNegotiated);
}

/// The branch answers `FLUSHING` with nothing flushing or stopping, as a sink
/// that failed to start does. This is also Live Recorder's TS mode.
#[test]
#[serial_test::serial(gl)]
fn flushing_from_the_recording_branch_does_not_stop_the_source() {
    run_ts_passthrough_refusing("rec_guard_flushing", gst::FlowError::Flushing);
}

/// A buffer with no PTS into an mp4 recording, the trigger of #759.
///
/// The recorder's muxer-intake probe drops such a buffer before `mp4mux` sees
/// it, so this passes with or without the boundary. It pins the end-to-end
/// claim: whatever the cause, the source goes on.
#[test]
#[serial_test::serial(gl)]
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
#[serial_test::serial(gl)]
fn an_error_in_the_video_branch_does_not_stop_the_source() {
    run_mp4_track_refusing("rec_guard_video", Track::Video, gst::FlowError::Error);
}

/// The audio input: the branch behind `audio_input_0` answers `ERROR`.
#[test]
#[serial_test::serial(gl)]
fn an_error_in_the_audio_branch_does_not_stop_the_source() {
    run_mp4_track_refusing("rec_guard_audio", Track::Audio, gst::FlowError::Error);
}

/// The video input: the branch behind `video_input_0` answers `FLUSHING`.
#[test]
#[serial_test::serial(gl)]
fn flushing_in_the_video_branch_does_not_stop_the_source() {
    run_mp4_track_refusing("rec_guard_vflush", Track::Video, gst::FlowError::Flushing);
}

/// The audio input: the branch behind `audio_input_0` answers `FLUSHING`.
#[test]
#[serial_test::serial(gl)]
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
    // The counting leg is there to count, so it does not preroll. Inferred from
    // CI, not measured: prerolling, it holds the one source thread, and the TS
    // recorder's `multifilesink`, brought in on the first caps, then waits for a
    // buffer that thread cannot deliver.
    pipeline
        .by_name(COUNTING_LEG)
        .expect("counting leg")
        .set_property("async", false);

    let running = Running(pipeline.clone());
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    wait_until("the unwritable branch to refuse a buffer", || {
        pushed.load(Ordering::SeqCst) >= 1 && input_src.last_flow_result().is_err()
    });
    let refusal = input_src.last_flow_result();
    crate::common::skip_notice(&format!(
        "{bad_id}: the recording branch returned {refusal:?}"
    ));

    // (a) The source keeps pushing.
    std::thread::sleep(Duration::from_millis(300));
    let settled = pushed.load(Ordering::SeqCst);
    let before = counter.load(Ordering::Relaxed);
    let files_before = recordings(tmp.path(), good_id).len();
    std::thread::sleep(WINDOW);
    let received = counter.load(Ordering::Relaxed) - before;
    assert!(
        received >= MIN_IN_WINDOW,
        "the counting leg received {received} buffers in {WINDOW:?} after the file error \
         (the branch returned {refusal:?}); at least {MIN_IN_WINDOW} expected"
    );

    // (b) The other recorder goes on to new fragments, with data in them.
    wait_until("the other recorder to open two more files", || {
        recordings(tmp.path(), good_id).len() >= files_before + 2
    });
    assert!(total_bytes(&recordings(tmp.path(), good_id)) > 0);

    // (c) The failed input is latched: nothing more goes into its branch.
    assert_eq!(
        pushed.load(Ordering::SeqCst),
        settled,
        "the failed input kept pushing into its branch"
    );
    let bus = pipeline.bus().expect("pipeline bus");
    let errors: Vec<gst::Message> =
        std::iter::from_fn(|| bus.pop_filtered(&[gst::MessageType::Error])).collect();
    assert_only_errors_from(&errors, bad_id, &sink);

    running.stop().expect("stopping the flow after the failure");
    assert!(all_null(&pipeline), "the stop left elements above NULL");
    Some(refusal)
}

/// The beta failure of #1353: an mp4 Recorder that cannot open its file.
#[test]
#[serial_test::serial(gl)]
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
#[serial_test::serial(gl)]
fn a_ts_recorder_that_cannot_open_its_file_does_not_stop_the_others() {
    run_two_recorders_one_unwritable(
        "rec_twots_good",
        "rec_twots_bad",
        "ts_passthrough",
        "ts_input",
        "multifilesink",
    );
}

/// Send EOS from the sources and wait until every sink has it. A recorder's
/// `splitmuxsink` passes EOS on only after it has finalised its file.
fn finish_with_eos(pipeline: &gst::Pipeline) {
    assert!(
        pipeline.send_event(gst::event::Eos::new()),
        "the flow refused EOS"
    );
    let bus = pipeline.bus().expect("pipeline bus");
    let message = bus
        .timed_pop_filtered(
            gst::ClockTime::from_seconds(DEADLINE.as_secs()),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        )
        .unwrap_or_else(|| panic!("no EOS from the flow within {DEADLINE:?}"));
    if let gst::MessageView::Error(err) = message.view() {
        panic!(
            "error while finishing the files: {} ({:?})",
            err.error(),
            err.debug()
        );
    }
}

/// Fail if the branch guard `guard` has latched. A latched guard answers `OK`
/// and drops its input, and nothing releases the latch, so it shows after a
/// stop: the guard is moved out of `pipeline`, which must be in NULL, into a
/// pipeline of its own, and has to pass one buffer on.
fn assert_not_latched(pipeline: &gst::Pipeline, guard: &gst::Element) {
    pipeline
        .remove(guard)
        .expect("take the guard out of the stopped flow");
    let alone = gst::Pipeline::new();
    let src = gst_app::AppSrc::builder().build();
    let sink = gst::ElementFactory::make("fakesink")
        .property("async", false)
        .property("sync", false)
        .build()
        .expect("fakesink");
    alone
        .add_many([src.upcast_ref::<gst::Element>(), guard, &sink])
        .unwrap();
    gst::Element::link_many([src.upcast_ref::<gst::Element>(), guard, &sink])
        .expect("link the guard on its own");
    // Test-only, so SeqCst.
    let reached = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&reached);
    sink.static_pad("sink")
        .expect("fakesink sink pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
            seen.fetch_add(1, Ordering::SeqCst);
            gst::PadProbeReturn::Ok
        });

    let _running = Running(alone.clone());
    alone
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    src.push_buffer(gst::Buffer::new()).expect("push a buffer");
    src.end_of_stream().expect("end of stream");
    let bus = alone.bus().expect("pipeline bus");
    let message = bus.timed_pop_filtered(
        gst::ClockTime::from_seconds(DEADLINE.as_secs()),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    assert!(
        matches!(
            message.as_ref().map(|m| m.view()),
            Some(gst::MessageView::Eos(_))
        ),
        "the guard on its own did not reach EOS: {message:?}"
    );
    assert_eq!(
        reached.load(Ordering::SeqCst),
        1,
        "{} latched: it drops its input",
        guard.name()
    );
}

/// A healthy flow with two mp4 Recorders, stopped once both have written. With
/// `finalise` the sources end with EOS first and both files are read back.
/// Without it the stop begins while data flows. Either way neither input may
/// have latched, so neither has logged its warning.
fn run_healthy_two_recorders(finalise: bool, progress: &Progress) {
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
    progress.at("starting");
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    progress.at("recording");
    wait_until("both recorders to write", || {
        counter.load(Ordering::Relaxed) > 60
            && total_bytes(&recordings(tmp.path(), "rec_stop_a")) > 0
            && total_bytes(&recordings(tmp.path(), "rec_stop_b")) > 0
    });
    for recorder in [&first, &second] {
        let src = recorder.input("video_input_0").static_pad("src").unwrap();
        assert_eq!(src.last_flow_result(), Ok(gst::FlowSuccess::Ok));
    }
    if finalise {
        progress.at("finishing with EOS");
        finish_with_eos(&pipeline);
    }
    progress.at("stopping");
    running.stop().expect("stopping a healthy flow");
    assert!(all_null(&pipeline), "the stop left elements above NULL");

    if finalise {
        progress.at("reading the files back");
        for prefix in ["rec_stop_a", "rec_stop_b"] {
            let files = recordings(tmp.path(), prefix);
            assert!(!files.is_empty(), "{prefix} wrote no file");
            for file in files {
                assert_eq!(
                    stream_kinds(&file, "mp4"),
                    (true, false),
                    "{} does not hold exactly one video stream",
                    file.display()
                );
            }
        }
    }

    progress.at("checking the guards");
    for recorder in [&first, &second] {
        assert_not_latched(&pipeline, &recorder.input("video_input_0"));
    }
}

/// Both Recorders of a healthy flow get EOS and finalise their files, and the
/// stop that follows latches neither input.
#[test]
#[serial_test::serial(gl)]
fn a_healthy_two_recorder_flow_stops_cleanly() {
    gst::init().unwrap();
    crate::common::init_static_plugins();
    if !plugins_ready() || !crate::common::plugins_available(&["mp4mux", "qtdemux"]) {
        return;
    }
    run_bounded(|progress| run_healthy_two_recorders(true, progress));
}

/// A stop while data flows, as a flow stop without EOS does, latches neither
/// input. That the guard passes on the `FLUSHING` a stop can cause is pinned by
/// `a_recording_guard_passes_flushing_while_its_pipeline_stops`.
#[test]
#[serial_test::serial(gl)]
fn a_stop_while_two_recorders_write_latches_neither_input() {
    gst::init().unwrap();
    crate::common::init_static_plugins();
    if !plugins_ready() {
        return;
    }
    run_bounded(|progress| run_healthy_two_recorders(false, progress));
}

/// An mp4 Recorder block for a flow, with one video track.
fn recorder_block(id: &str, filename_prefix: &str) -> BlockInstance {
    let properties: HashMap<String, PropertyValue> = [
        ("container", PropertyValue::String("mp4".into())),
        ("num_video_tracks", PropertyValue::UInt(1)),
        ("num_audio_tracks", PropertyValue::UInt(0)),
        ("output_dir", PropertyValue::String("recordings".into())),
        (
            "filename_prefix",
            PropertyValue::String(filename_prefix.to_string()),
        ),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    let computed_external_pads = RecorderBuilder.get_external_pads(&properties);
    BlockInstance {
        id: id.to_string(),
        block_definition_id: "builtin.recorder".to_string(),
        name: None,
        properties,
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads,
    }
}

/// The stop of #1353 through `PipelineManager`, as a flow stop makes it: a flow
/// with an mp4 Recorder that cannot open its file stops, and the pipeline
/// reaches NULL.
///
/// A `valve` holds the source back until the flow has started, so that the
/// start cannot race the file error.
#[test]
#[serial_test::serial(gl)]
fn a_flow_with_an_unwritable_recorder_stops() {
    gst::init().unwrap();
    crate::common::init_static_plugins();
    if !plugins_ready() || !crate::common::plugins_available(&["valve"]) {
        return;
    }
    run_bounded(|progress| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        runtime.block_on(async {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mut flow = Flow::new("unwritable_recorder_stop");
            flow.elements.push(elem("src", "videotestsrc", vec![]));
            flow.elements.push(elem(
                "enc",
                "x264enc",
                vec![("key-int-max", PropertyValue::UInt(10))],
            ));
            flow.elements.push(elem(
                "gate",
                "valve",
                vec![("drop", PropertyValue::Bool(true))],
            ));
            flow.blocks
                .push(recorder_block("rec_flow_good", "rec_flow_good"));
            flow.blocks
                .push(recorder_block("rec_flow_bad", "no_such_folder/rec"));
            link(&mut flow, "src:src", "enc:sink");
            link(&mut flow, "enc:src", "gate:sink");
            link(&mut flow, "gate:src", "rec_flow_good:video_in_0");
            link(&mut flow, "gate:src", "rec_flow_bad:video_in_0");

            progress.at("building the flow");
            let mut manager = crate::common::manager::build_with(
                &flow,
                EventBroadcaster::with_capacity(64),
                tmp.path().to_path_buf(),
            )
            .expect("PipelineManager builds");
            let pipeline = manager.pipeline().clone();
            // Dropped before the manager, also when an assertion fails, so the
            // pipeline is never disposed above NULL.
            let running = Running(pipeline.clone());

            let input_src = pipeline
                .by_name("rec_flow_bad:video_input_0")
                .and_then(|input| input.static_pad("src"))
                .expect("the failing recorder's input");
            let sink = pipeline
                .by_name("rec_flow_bad:splitmuxsink")
                .expect("the failing recorder's sink");

            progress.at("starting the flow");
            manager.start().expect("the flow starts");
            pipeline
                .by_name("gate")
                .expect("the valve")
                .set_property("drop", false);

            progress.at("waiting for the file error");
            wait_until("the unwritable branch to refuse a buffer", || {
                input_src.last_flow_result().is_err()
            });
            wait_until("the other recorder to write", || {
                total_bytes(&recordings(tmp.path(), "rec_flow_good")) > 0
            });
            std::thread::sleep(WINDOW);
            // The case under test: without a sink left behind the pipeline, a
            // plain `set_state(Null)` would pass as well.
            assert!(
                sink.current_state() < pipeline.current_state()
                    && sink.pending_state() != gst::State::VoidPending,
                "the failed sink is {:?} pending {:?} in a pipeline at {:?}",
                sink.current_state(),
                sink.pending_state(),
                pipeline.current_state()
            );

            progress.at("stopping the flow");
            let stopped = manager.stop();
            assert!(
                matches!(stopped, Ok(PipelineState::Null)),
                "stopping the flow after the failure: {stopped:?}"
            );
            assert!(all_null(&pipeline), "the stop left elements above NULL");
            drop(running);
        });
    });
}

/// What block health says about the failed input of `rec_health_bad`.
const CONTAINED_DETAIL: &str =
    "recording input rec_health_bad:video_input_0 failed - it stays off until the flow restarts";

/// A contained recording failure shows in block health (#962): a flow with an
/// mp4 Recorder that cannot open its file reports that block `failed`, naming
/// the input, announces it with `BlockHealthChanged`, still sends the
/// `PipelineError`, and stays `failed` once the branch has gone idle. The
/// source keeps running.
///
/// The health scan may also find a parked pad task inside the failed
/// `splitmuxsink`, so the test asserts the input's own text in the detail, not
/// `failed` alone. It fails with the health change removed.
#[test]
#[serial_test::serial(gl)]
fn a_contained_recording_failure_is_reported_in_block_health() {
    gst::init().unwrap();
    crate::common::init_static_plugins();
    if !plugins_ready() || !crate::common::plugins_available(&["valve"]) {
        return;
    }
    run_bounded(|progress| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        runtime.block_on(async {
            // The bus watch is a glib signal watch: it only dispatches while a
            // main loop runs, and the `PipelineError` comes from it.
            let main_loop = gst::glib::MainLoop::new(None, false);
            let _main_loop = MainLoopThread::run(main_loop);

            let tmp = tempfile::tempdir().expect("tempdir");
            let mut flow = Flow::new("unwritable_recorder_health");
            flow.elements.push(elem(
                "src",
                "videotestsrc",
                vec![("is-live", PropertyValue::Bool(true))],
            ));
            flow.elements.push(elem(
                "enc",
                "x264enc",
                vec![("key-int-max", PropertyValue::UInt(10))],
            ));
            flow.elements.push(elem(
                "gate",
                "valve",
                vec![("drop", PropertyValue::Bool(true))],
            ));
            flow.blocks
                .push(recorder_block("rec_health_good", "rec_health_good"));
            flow.blocks
                .push(recorder_block("rec_health_bad", "no_such_folder/rec"));
            link(&mut flow, "src:src", "enc:sink");
            link(&mut flow, "enc:src", "gate:sink");
            link(&mut flow, "gate:src", "rec_health_good:video_in_0");
            link(&mut flow, "gate:src", "rec_health_bad:video_in_0");

            progress.at("building the flow");
            let events = EventBroadcaster::with_capacity(4096);
            let mut received = events.subscribe();
            let mut manager =
                crate::common::manager::build_with(&flow, events, tmp.path().to_path_buf())
                    .expect("PipelineManager builds");
            let pipeline = manager.pipeline().clone();
            // Dropped before the manager, also when an assertion fails, so the
            // pipeline is never disposed above NULL.
            let running = Running(pipeline.clone());

            // What the source side delivers to the recorders. Test-only.
            let delivered = Arc::new(AtomicU64::new(0));
            let seen = Arc::clone(&delivered);
            pipeline
                .by_name("gate")
                .and_then(|gate| gate.static_pad("src"))
                .expect("the valve's src pad")
                .add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
                    seen.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });

            progress.at("starting the flow");
            manager.start().expect("the flow starts");
            pipeline
                .by_name("gate")
                .expect("the valve")
                .set_property("drop", false);

            progress.at("waiting for the block to be reported failed");
            let mut announced = false;
            let mut pipeline_error = false;
            let mut drain = |announced: &mut bool, pipeline_error: &mut bool| {
                use tokio::sync::broadcast::error::TryRecvError;
                loop {
                    match received.try_recv() {
                        Ok(StromEvent::BlockHealthChanged {
                            block_id,
                            status,
                            detail,
                            ..
                        }) => {
                            assert_ne!(
                                block_id,
                                "rec_health_good",
                                "the healthy recorder changed health: {status:?} {detail:?}"
                            );
                            if block_id == "rec_health_bad" {
                                assert_eq!(
                                    status,
                                    BlockHealthStatus::Failed,
                                    "the failed recorder was reported recovered"
                                );
                                *announced |= detail.is_some_and(|d| d.contains(CONTAINED_DETAIL));
                            }
                        }
                        Ok(StromEvent::PipelineError { .. }) => *pipeline_error = true,
                        Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                        Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                    }
                }
            };
            let reported = |health: &[BlockHealth]| {
                health.iter().any(|h| {
                    h.block_id == "rec_health_bad"
                        && h.status == BlockHealthStatus::Failed
                        && h.detail
                            .as_deref()
                            .is_some_and(|d| d.contains(CONTAINED_DETAIL))
                })
            };
            assert!(
                poll(|| {
                    drain(&mut announced, &mut pipeline_error);
                    announced && pipeline_error && reported(&manager.get_block_health())
                }),
                "BlockHealthChanged: {announced}, PipelineError: {pipeline_error}, health: {:?}",
                manager.get_block_health()
            );

            // The branch is idle now: its guard drops everything. Watch over
            // several scans (one every 2 s) that the block stays failed.
            progress.at("watching that the block stays failed");
            let before = delivered.load(Ordering::Relaxed);
            let watch_until = Instant::now() + Duration::from_secs(7);
            while Instant::now() < watch_until {
                drain(&mut announced, &mut pipeline_error);
                let health = manager.get_block_health();
                assert!(reported(&health), "no longer reported: {health:?}");
                let good_failed = health
                    .iter()
                    .any(|h| h.block_id == "rec_health_good" && h.status.is_failed());
                assert!(
                    !good_failed,
                    "the healthy recorder reads as failed: {health:?}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            let during = delivered.load(Ordering::Relaxed) - before;
            assert!(
                during >= MIN_IN_WINDOW,
                "the source delivered {during} buffers while the block was failed"
            );

            progress.at("stopping the flow");
            let stopped = manager.stop();
            assert!(
                matches!(stopped, Ok(PipelineState::Null)),
                "stopping the flow after the failure: {stopped:?}"
            );
            drop(running);
        });
    });
}

/// A GLib main loop on its own thread, quit when dropped.
struct MainLoopThread {
    main_loop: gst::glib::MainLoop,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MainLoopThread {
    fn run(main_loop: gst::glib::MainLoop) -> Self {
        let running = main_loop.clone();
        let thread = std::thread::spawn(move || running.run());
        Self {
            main_loop,
            thread: Some(thread),
        }
    }
}

impl Drop for MainLoopThread {
    fn drop(&mut self) {
        // `quit` before `run` has started is lost, so wait for it.
        while !self.main_loop.is_running() {
            std::thread::yield_now();
        }
        self.main_loop.quit();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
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
#[serial_test::serial(gl)]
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
#[serial_test::serial(gl)]
fn a_live_recorder_track_failure_does_not_stop_the_source_flushing() {
    run_live_recorder_track_refusing(
        "lrec_guard_flushing",
        Track::Video,
        gst::FlowError::Flushing,
    );
}

/// The video track's branch answers `ERROR`, as a muxer refusing a buffer does.
#[test]
#[serial_test::serial(gl)]
fn a_live_recorder_track_failure_does_not_stop_the_source_error() {
    run_live_recorder_track_refusing("lrec_guard_error", Track::Video, gst::FlowError::Error);
}

/// The video track's branch answers `NOT_NEGOTIATED`.
#[test]
#[serial_test::serial(gl)]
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
#[serial_test::serial(gl)]
fn a_live_recorder_audio_track_failure_does_not_stop_the_source() {
    run_live_recorder_track_refusing("lrec_guard_audio", Track::Audio, gst::FlowError::Error);
}
