//! Regression tests for the recorder block, each built through the real
//! `RecorderBuilder` and fed from test sources the way a flow would feed it.
//!
//! One module per defect, each with the counterpart that keeps its fix from
//! being satisfied by breaking recording:
//! - `idle_input`: an unfed `splitmuxsink` recorder must not hold the pipeline
//!   short of PLAYING.
//! - `ts_passthrough_idle`: the same for the `multifilesink` of `ts_passthrough`.
//! - `unfed_track`: `splitmuxsink` pads go to connected tracks only, and to
//!   every connected track before data flows.
//! - `activation_during_preroll`: a sink activated while the pipeline is on its
//!   way to PAUSED stays behind it, and short recordings reach EOS (#1749).
//! - `stalled_track`, in `recorder_stall_test`: a track that stops delivering
//!   must not freeze the rest.
//! - `late_first_data`: a recorder whose first buffer arrives after the flow is
//!   PLAYING must not pull the pipeline back to PAUSED.
//! - `splitmux_threading`: one upstream streaming task feeding every track must
//!   not deadlock `splitmuxsink`.
//! - `wait_for_eos_report_test`: a timeout of the EOS wait reports the state of
//!   the pipeline (#1439).

use crate::common;
use crate::recorder;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use strom::blocks::builtin::recorder::{RecorderBuilder, SPLITMUXSINK_SUFFIX};
use strom::blocks::BlockBuilder;
use strom::events::EventBroadcaster;
use strom_types::PropertyValue;

use recorder::*;

use gstreamer as gst;
use gstreamer::prelude::*;

/// Live H.264 into `target`.
fn feed_video(pipeline: &gst::Pipeline, target: &gst::Element, num_buffers: i32) {
    video_source(pipeline, num_buffers, true)
        .link(target)
        .expect("link video into recorder");
}

/// An input that stays connected but never carries data, like an encoder behind
/// a WHIP slot with no publisher, or a TS ingest slot nobody has connected to.
fn feed_nothing(pipeline: &gst::Pipeline, target: &gst::Element) {
    let src = gst::ElementFactory::make("appsrc")
        .property("is-live", true)
        .property_from_str("format", "time")
        .build()
        .expect("appsrc");
    pipeline.add(&src).unwrap();
    src.link(target).expect("link silent source into recorder");
}

/// How many of the last bus messages a timeout report keeps.
const RECENT_MESSAGES: usize = 40;

/// One line per bus message, short enough to read forty of them in a CI log.
fn describe_message(msg: &gst::Message) -> String {
    let src = msg
        .src()
        .map(|s| s.path_string().to_string())
        .unwrap_or_else(|| "<no source>".to_string());
    match msg.view() {
        gst::MessageView::StateChanged(sc) => format!(
            "{src}: state-changed {:?} -> {:?} (pending {:?})",
            sc.old(),
            sc.current(),
            sc.pending()
        ),
        _ => format!("{src}: {:?}", msg.type_()),
    }
}

/// Keep the last `RECENT_MESSAGES` lines, with a run of identical ones as one
/// line and a count. A stuck pipeline can repeat one message (`AsyncDone` in
/// #1749) often enough to push every state change out of the report.
fn push_recent(recent: &mut VecDeque<(String, usize)>, line: String) {
    if let Some((last, count)) = recent.back_mut() {
        if *last == line {
            *count += 1;
            return;
        }
    }
    if recent.len() == RECENT_MESSAGES {
        recent.pop_front();
    }
    recent.push_back((line, 1));
}

/// One line for a pad: whether it is linked, what its flags say, which sticky
/// events (stream-start, caps, segment, EOS) reached it and the last flow result.
/// No buffer probe, so it does not say whether a buffer passed.
fn describe_pad(element: &gst::Element, pad: &gst::Pad) -> String {
    let mut sticky = Vec::new();
    pad.sticky_events_foreach(|event| {
        sticky.push(format!("{:?}", event.type_()));
        std::ops::ControlFlow::Continue(gst::EventForeachAction::Keep)
    });
    format!(
        "    {}.{}: {:?} linked={} flags={:?} sticky={:?} last_flow={:?} caps={}\n",
        element.name(),
        pad.name(),
        pad.direction(),
        pad.is_linked(),
        pad.pad_flags(),
        sticky,
        pad.last_flow_result(),
        pad.current_caps()
            .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
            .unwrap_or_else(|| "none".to_string()),
    )
}

/// What each `splitmuxsink` is waiting for: the pads of the bin and of every
/// element in it (the muxer among them), the fill of its queues and how many
/// buffers its file sink rendered (#1749).
fn splitmux_report(pipeline: &gst::Pipeline) -> String {
    let mut report = String::new();
    for element in pipeline.iterate_recurse().into_iter().flatten() {
        if !element
            .factory()
            .is_some_and(|f| f.name() == "splitmuxsink")
        {
            continue;
        }
        let Some(bin) = element.downcast_ref::<gst::Bin>() else {
            continue;
        };
        report.push_str(&format!("inside {}:\n", element.name()));
        let children = bin.iterate_recurse().into_iter().flatten();
        for child in std::iter::once(element.clone()).chain(children) {
            for pad in child.pads() {
                report.push_str(&describe_pad(&child, &pad));
            }
            let Some(factory) = child.factory() else {
                continue;
            };
            if factory.name() == "queue" {
                report.push_str(&format!(
                    "    {}: current-level-buffers={}\n",
                    child.name(),
                    child.property::<u32>("current-level-buffers")
                ));
            } else if factory.name() == "filesink" {
                report.push_str(&format!(
                    "    {}: stats={:?}\n",
                    child.name(),
                    child.property::<gst::Structure>("stats")
                ));
            }
        }
    }
    report
}

/// What a stuck pipeline looks like: the state of every element, the pads inside
/// each `splitmuxsink`, the last bus messages, and the graph as dot data (paste
/// it into a Graphviz viewer). Taken by the caller before the pipeline goes to
/// Null, which erases it.
fn timeout_report(pipeline: &gst::Pipeline, recent: &VecDeque<(String, usize)>) -> String {
    let mut report = String::new();
    let (_, current, pending) = pipeline.state(gst::ClockTime::ZERO);
    report.push_str(&format!(
        "pipeline {}: {current:?} (pending {pending:?})\n",
        pipeline.name()
    ));
    for element in pipeline.iterate_recurse().into_iter().flatten() {
        let (result, current, pending) = element.state(gst::ClockTime::ZERO);
        report.push_str(&format!(
            "  {}: {current:?} (pending {pending:?}) result={result:?} locked={}\n",
            element.name(),
            element.is_locked_state()
        ));
    }
    report.push_str(&splitmux_report(pipeline));
    report.push_str(&format!(
        "last {} bus messages, oldest first:\n",
        recent.len()
    ));
    for (line, count) in recent {
        report.push_str(&format!("  {line} (x{count})\n"));
    }
    report.push_str("pipeline graph (dot):\n");
    report.push_str(&pipeline.debug_to_dot_data(gst::DebugGraphDetails::all()));
    report
}

/// Wait up to `timeout` for EOS on the pipeline bus. Panics on a pipeline
/// error. If the time runs out first, returns the state of the pipeline at that
/// moment (see `timeout_report`) instead of throwing it away.
fn wait_for_eos_report(pipeline: &gst::Pipeline, timeout: Duration) -> Result<(), String> {
    let bus = pipeline.bus().expect("pipeline has a bus");
    let deadline = Instant::now() + timeout;
    let mut recent: VecDeque<(String, usize)> = VecDeque::with_capacity(RECENT_MESSAGES);
    while Instant::now() < deadline {
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Eos(_) => return Ok(()),
            gst::MessageView::Error(err) => panic!(
                "pipeline error from {:?}: {} ({:?})",
                err.src().map(|s| s.path_string()),
                err.error(),
                err.debug()
            ),
            _ => push_recent(&mut recent, describe_message(&msg)),
        }
    }
    Err(timeout_report(pipeline, &recent))
}

/// Wait up to `timeout` for EOS on the pipeline bus. Panics on a pipeline
/// error; returns false if the time runs out first, after printing the state
/// of the pipeline to stderr. The report is taken here, before the caller can
/// set the pipeline to Null (#1439).
fn wait_for_eos(pipeline: &gst::Pipeline, timeout: Duration) -> bool {
    match wait_for_eos_report(pipeline, timeout) {
        Ok(()) => true,
        Err(report) => {
            eprintln!("timed out waiting for EOS after {timeout:?}\n{report}");
            false
        }
    }
}

/// The timeout report has to carry what #1439 needs, and has to be built
/// without a recorder or a media file: a pipeline that never sends EOS stands
/// in for the stuck one.
mod wait_for_eos_report_test {
    use super::*;

    #[test]
    fn a_timeout_reports_element_states_and_recent_messages() {
        gst::init().expect("gst init");

        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("appsrc")
            .name("never_eos_src")
            .property("is-live", true)
            .build()
            .expect("appsrc");
        let sink = gst::ElementFactory::make("fakesink")
            .name("never_eos_sink")
            .build()
            .expect("fakesink");
        pipeline.add_many([&src, &sink]).unwrap();
        src.link(&sink).unwrap();

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let result = wait_for_eos_report(&pipeline, Duration::from_secs(1));
        pipeline.set_state(gst::State::Null).unwrap();

        let report = result.expect_err("a pipeline that never ends must time out");
        for needle in [
            "never_eos_src",
            "never_eos_sink",
            "state-changed",
            "last ",
            "digraph",
        ] {
            assert!(
                report.contains(needle),
                "report lacks {needle:?}:\n{report}"
            );
        }
    }

    /// The pads inside `splitmuxsink` are what names the wait (#1749). The
    /// pipeline is never started: requesting the pad is enough to create the
    /// muxer and the queue in front of it.
    #[test]
    fn a_report_lists_the_pads_inside_splitmuxsink() {
        gst::init().expect("gst init");
        if !common::plugins_available(&["splitmuxsink", "matroskamux"]) {
            return;
        }

        let pipeline = gst::Pipeline::new();
        let mux = gst::ElementFactory::make("matroskamux")
            .name("report_mux")
            .build()
            .expect("matroskamux");
        let sink = gst::ElementFactory::make("splitmuxsink")
            .name("report_sink")
            .property("muxer", &mux)
            .build()
            .expect("splitmuxsink");
        pipeline.add(&sink).unwrap();
        let template = sink.pad_template("audio_%u").expect("audio template");
        sink.request_pad(&template, Some("audio_0"), None)
            .expect("audio pad");

        let report = timeout_report(&pipeline, &VecDeque::new());

        for needle in [
            "inside report_sink:",
            "report_sink.audio_0: Sink linked=false",
            "report_mux.audio_0: Sink linked=true",
            "current-level-buffers=0",
        ] {
            assert!(
                report.contains(needle),
                "report lacks {needle:?}:\n{report}"
            );
        }
    }

    #[test]
    fn repeated_messages_are_counted_and_do_not_push_others_out() {
        let mut recent = VecDeque::new();
        push_recent(&mut recent, "state-changed".to_string());
        for _ in 0..RECENT_MESSAGES * 2 {
            push_recent(&mut recent, "AsyncDone".to_string());
        }

        assert_eq!(
            Vec::from(recent),
            vec![
                ("state-changed".to_string(), 1),
                ("AsyncDone".to_string(), RECENT_MESSAGES * 2),
            ]
        );
    }
}

/// Run a pipeline holding recorders with data and without: it must reach
/// PLAYING, then record for three seconds. Returns the state it reached.
fn play_for_three_seconds(
    pipeline: &gst::Pipeline,
) -> (
    Result<gst::StateChangeSuccess, gst::StateChangeError>,
    gst::State,
    gst::State,
) {
    pipeline
        .set_state(gst::State::Playing)
        .expect("pipeline accepts PLAYING");
    let state = pipeline.state(gst::ClockTime::from_seconds(15));
    // Let the fed recorder write before tearing the pipeline down.
    std::thread::sleep(Duration::from_secs(3));
    state
}

fn assert_reached_playing(
    state: (
        Result<gst::StateChangeSuccess, gst::StateChangeError>,
        gst::State,
        gst::State,
    ),
    what: &str,
) {
    let (result, current, pending) = state;
    assert_eq!(
        (result.expect("pipeline state readable"), current, pending),
        (
            gst::StateChangeSuccess::Success,
            gst::State::Playing,
            gst::State::VoidPending
        ),
        "{what} with no data held the pipeline out of PLAYING"
    );
}

/// A `splitmuxsink` only completes READY->PAUSED once it has prerolled a
/// buffer, so a recorder whose input carries no data holds the whole pipeline
/// short of PLAYING. A flow where only some inputs are live — remote presenters
/// who have not connected yet, each with their own recorder — puts recorders in
/// exactly that position, and the flow then does not run at all: the recorder
/// on the input that *is* live writes nothing either.
///
/// The two tests are a pair: one asserts an input with no data does not block
/// PLAYING, the other that a recorder still records once data arrives. Keeping
/// the sink locked for good would satisfy the first and break recording.
mod idle_input {
    use super::*;

    /// One recorder with data, one without: the pipeline must reach PLAYING,
    /// and the recorder that has data must write a file.
    ///
    /// Without the fix the pipeline never leaves PAUSED, so neither recorder
    /// writes anything — which is why an unfed input costs the recordings of
    /// every input that *is* live, not just its own.
    #[test]
    fn recorder_without_data_does_not_block_playing() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();

        let pipeline = gst::Pipeline::new();
        let live = add_mp4_recorder(&pipeline, "rec_live", media_root, 1, 0);
        let idle = add_mp4_recorder(&pipeline, "rec_idle", media_root, 1, 0);
        feed_video(&pipeline, &live.input("video_input_0"), 60);
        feed_nothing(&pipeline, &idle.input("video_input_0"));
        live.run_setups();
        idle.run_setups();

        let state = play_for_three_seconds(&pipeline);
        let live_files = recordings(media_root, "rec_live");
        let idle_files = recordings(media_root, "rec_idle");
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");

        assert_reached_playing(state, "a recorder");
        assert!(
            !live_files.is_empty(),
            "the recorder with data wrote no file; files present: {:?}",
            recordings(media_root, "")
        );
        assert!(
            total_bytes(&live_files) > 0,
            "the recorder with data wrote an empty file"
        );

        // The idle recorder never got data, so it must not have written anything.
        assert_eq!(
            total_bytes(&idle_files),
            0,
            "the recorder with no data wrote content: {:?}",
            idle_files
        );
    }

    /// A recorder that gets data must still record it.
    ///
    /// Counterpart to the test above: a sink kept out of the pipeline for good
    /// would satisfy that one and stop every recording.
    #[test]
    fn recorder_with_data_still_records() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();

        let pipeline = gst::Pipeline::new();
        let rec = add_mp4_recorder(&pipeline, "rec_live", media_root, 1, 0);
        feed_video(&pipeline, &rec.input("video_input_0"), 60);
        rec.run_setups();

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let reached_eos = wait_for_eos(&pipeline, Duration::from_secs(30));
        let files = recordings(media_root, "rec_live");
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");

        assert!(reached_eos, "pipeline never reached EOS within 30s");
        assert!(!files.is_empty(), "no recording was written");
        assert!(
            total_bytes(&files) > 0,
            "the recording is empty: {:?}",
            files
        );
    }
}

/// #750 kept an unfed recorder from holding the pipeline short of PLAYING, but
/// only on the `splitmuxsink` path. A `ts_passthrough` recorder builds a
/// `multifilesink` instead, which #750 left untouched — and a `GstBaseSink`
/// with `async` at its default still waits for a preroll buffer it will never
/// get, so one idle TS recorder stalls every other recorder in the flow.
///
/// The two tests are a pair, mirroring `idle_input`: one asserts an input with
/// no data does not block PLAYING, the other that a fed recorder still writes.
/// Locking the sink for good would satisfy the first and break recording.
mod ts_passthrough_idle {
    use super::*;

    /// A `ts_passthrough` recorder, returning its TS input element. The fixed
    /// build declares no internal links and links its sink from the caps probe
    /// instead; `add_recorder` making whatever links the block declares is what
    /// keeps this honest against the unfixed build too.
    fn add_ts_recorder(
        pipeline: &gst::Pipeline,
        instance_id: &str,
        media_root: &Path,
    ) -> gst::Element {
        add_recorder(
            pipeline,
            instance_id,
            media_root,
            &[("container", PropertyValue::String("ts_passthrough".into()))],
        )
        .input("ts_input")
    }

    /// Live MPEG-TS into `target`.
    fn feed_mpegts(pipeline: &gst::Pipeline, target: &gst::Element, num_buffers: i32) {
        let enc = video_source(pipeline, num_buffers, true);
        let parse = gst::ElementFactory::make("h264parse")
            .build()
            .expect("h264parse");
        let mux = gst::ElementFactory::make("mpegtsmux")
            .build()
            .expect("mpegtsmux");
        pipeline.add_many([&parse, &mux]).unwrap();
        gst::Element::link_many([&enc, &parse, &mux]).unwrap();
        mux.link(target).expect("link muxer into recorder");
    }

    /// One TS recorder with data, one without: the pipeline must reach PLAYING,
    /// and the recorder that has data must write a file.
    ///
    /// Without the fix the unfed `multifilesink` never prerolls, so the
    /// pipeline stays in PAUSED and the *fed* recorder writes nothing either —
    /// which is why one idle input costs the recordings of every input that is
    /// live.
    #[test]
    fn ts_passthrough_recorder_without_data_does_not_block_playing() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();

        let pipeline = gst::Pipeline::new();
        let live_input = add_ts_recorder(&pipeline, "ts_live", media_root);
        let idle_input = add_ts_recorder(&pipeline, "ts_idle", media_root);
        feed_mpegts(&pipeline, &live_input, 60);
        feed_nothing(&pipeline, &idle_input);

        let state = play_for_three_seconds(&pipeline);
        let live = recordings(media_root, "ts_live");
        let idle = recordings(media_root, "ts_idle");
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");

        assert_reached_playing(state, "a ts_passthrough recorder");
        assert!(
            total_bytes(&live) > 0,
            "the TS recorder with data wrote nothing; files present: {:?}",
            live
        );

        // The idle recorder never got data, so it must not have written anything.
        assert!(
            idle.is_empty(),
            "the TS recorder with no data wrote files: {:?}",
            idle
        );
    }

    /// A TS recorder that gets data must still record it.
    ///
    /// Counterpart to the test above: a sink kept out of the pipeline for good
    /// would satisfy that one and stop every TS recording.
    #[test]
    fn ts_passthrough_recorder_with_data_still_records() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();

        let pipeline = gst::Pipeline::new();
        let input = add_ts_recorder(&pipeline, "ts_live", media_root);
        feed_mpegts(&pipeline, &input, 60);

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let reached_eos = wait_for_eos(&pipeline, Duration::from_secs(30));
        let files = recordings(media_root, "ts_live");
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");

        assert!(reached_eos, "pipeline never reached EOS within 30s");
        assert!(
            total_bytes(&files) > 0,
            "the TS recording is empty: {:?}",
            files
        );
    }
}

/// The size and time limits of a `ts_passthrough` recorder, and their absence,
/// which set the `next-file` mode of its `multifilesink` (#1684, #1685).
mod ts_passthrough_split {
    use super::*;

    fn record(num_buffers: i32, pattern: &str, limit: (&str, u64), media_root: &Path) {
        let pipeline = gst::Pipeline::new();
        let rec = add_recorder(
            &pipeline,
            "ts_split",
            media_root,
            &[
                ("container", PropertyValue::String("ts_passthrough".into())),
                (limit.0, PropertyValue::UInt(limit.1)),
            ],
        );
        b_frame_ts_source(&pipeline, num_buffers, pattern)
            .link(&rec.input("ts_input"))
            .expect("link muxer into recorder");
        play_to_eos(&pipeline);
    }

    #[test]
    fn ts_passthrough_without_a_limit_writes_one_file() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let pipeline = gst::Pipeline::new();
        let rec = add_recorder(
            &pipeline,
            "ts_one",
            tmp.path(),
            &[
                ("container", PropertyValue::String("ts_passthrough".into())),
                ("max_size_time_secs", PropertyValue::UInt(0)),
                ("max_size_mb", PropertyValue::UInt(0)),
            ],
        );
        let mux = b_frame_ts_source(&pipeline, BROKEN_TS_FRAMES, "snow");
        let (ts, fed) = break_ts_midway(&pipeline, &mux);
        ts.link(&rec.input("ts_input"))
            .expect("link TS into recorder");
        play_to_eos(&pipeline);
        assert_one_whole_ts_file(&recordings(tmp.path(), "ts_one"), &fed);
    }

    #[test]
    fn ts_passthrough_splits_by_time() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        record(390, "smpte", ("max_size_time_secs", 4), tmp.path());
        assert_split_every_four_seconds(&recordings(tmp.path(), "ts_split"));
    }

    #[test]
    fn ts_passthrough_splits_by_size() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        record(150, "snow", ("max_size_mb", 1), tmp.path());
        assert_split_by_size(&recordings(tmp.path(), "ts_split"), 1024 * 1024);
    }
}

/// The recording sink joins from a caps probe, on a streaming thread, while the
/// pipeline may still be changing state. A sink taken to PLAYING ahead of the
/// pipeline could be left short of it for good, with no EOS (#1749).
mod activation_during_preroll {
    use super::*;

    /// Activates the sink while a second, unfed sink holds the pipeline short
    /// of PAUSED, so the order of events does not depend on timing.
    #[test]
    fn the_recording_sink_does_not_get_ahead_of_the_pipeline() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let pipeline = gst::Pipeline::new();
        let rec = add_mp4_recorder(&pipeline, "rec", tmp.path(), 0, 1);
        let audio = audio_source(&pipeline, 50, false);
        audio
            .link(&rec.input("audio_input_0"))
            .expect("link audio into recorder");
        rec.run_setups();

        let gate = gst::ElementFactory::make("appsrc").build().expect("appsrc");
        let gate_sink = gst::ElementFactory::make("fakesink")
            .build()
            .expect("fakesink");
        pipeline.add_many([&gate, &gate_sink]).unwrap();
        gate.link(&gate_sink).unwrap();

        // Holds the caps back until `set_state` has returned.
        let audio_src = audio.static_pad("src").expect("encoder src pad");
        let block = audio_src
            .add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
                gst::PadProbeReturn::Ok
            })
            .expect("block probe");

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        audio_src.remove_probe(block);

        let sink = pipeline
            .by_name(&format!("rec:{SPLITMUXSINK_SUFFIX}"))
            .expect("recording sink");
        // The caps probe links the pad after it has set the sink's state.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sink.sink_pads().iter().any(|pad| pad.is_linked()) {
            assert!(Instant::now() < deadline, "the track was never linked");
            std::thread::sleep(Duration::from_millis(10));
        }

        let (_, pipeline_current, pipeline_pending) = pipeline.state(gst::ClockTime::ZERO);
        let (_, sink_current, sink_pending) = sink.state(gst::ClockTime::ZERO);

        // Open the gate: EOS prerolls its sink.
        let flow: gst::FlowReturn = gate.emit_by_name("end-of-stream", &[]);
        let report = wait_for_eos_report(&pipeline, Duration::from_secs(30));
        let files = recordings(tmp.path(), "rec");
        pipeline.set_state(gst::State::Null).unwrap();

        assert_eq!(
            (pipeline_current, pipeline_pending),
            (gst::State::Ready, gst::State::Playing),
            "the gate did not hold the pipeline short of PAUSED"
        );
        assert!(
            sink_current != gst::State::Playing && sink_pending != gst::State::Playing,
            "the recording sink got ahead of the pipeline: {sink_current:?} \
             (pending {sink_pending:?})"
        );
        assert_eq!(flow, gst::FlowReturn::Ok, "end-of-stream on the gate");
        if let Err(report) = report {
            panic!("pipeline never reached EOS within 30s\n{report}");
        }
        assert!(total_bytes(&files) > 0, "no recording: {files:?}");
    }

    /// The stall itself is a race (about one run in twenty in CI), so the short
    /// feed is repeated on fresh pipelines.
    #[test]
    fn short_audio_only_recordings_reach_eos_every_time() {
        if !plugins_available() {
            return;
        }

        for (container, muxer) in [
            ("mp4", "mp4mux"),
            ("mkv", "matroskamux"),
            ("mpegts", "mpegtsmux"),
        ] {
            if !common::plugins_available(&[muxer]) {
                continue;
            }
            for cycle in 1..=30 {
                let tmp = tempfile::tempdir().expect("tempdir");
                let pipeline = gst::Pipeline::new();
                let rec = add_recorder(
                    &pipeline,
                    "rec",
                    tmp.path(),
                    &[("container", PropertyValue::String(container.to_string()))],
                );
                audio_source(&pipeline, 50, false)
                    .link(&rec.input("audio_input_0"))
                    .expect("link audio into recorder");
                rec.run_setups();

                pipeline
                    .set_state(gst::State::Playing)
                    .expect("pipeline goes to PLAYING");
                let report = wait_for_eos_report(&pipeline, Duration::from_secs(30));
                let files = recordings(tmp.path(), "rec");
                pipeline.set_state(gst::State::Null).unwrap();

                if let Err(report) = report {
                    panic!("{container}, cycle {cycle}: no EOS within 30s\n{report}");
                }
                assert!(
                    total_bytes(&files) > 0,
                    "{container}, cycle {cycle}: no recording: {files:?}"
                );
            }
        }
    }
}

/// How the recorder hands out `splitmuxsink` sink pads.
///
/// `splitmuxsink` releases a GOP only once every requested pad has reached the
/// next GOP, so a pad that is never fed makes it write nothing at all. An
/// unconnected track must not get one — but every connected track must, before
/// any data flows. Requesting lazily from the caps probes fails that second
/// way: the muxer starts on the first track's data, after which mp4mux refuses
/// the second pad and matroskamux grants it but drops the data.
///
/// These tests assert on the streams inside the file, not its size: a dropped
/// track still leaves a large, valid, single-stream recording.
pub(crate) mod unfed_track {
    use super::*;

    /// The muxers and demuxers are per-container, so they are checked where
    /// they are used rather than in `REQUIRED` — but through the same assert.
    /// Checking them directly let a runner without the isomp4 or matroska
    /// plugins skip green with `STROM_REQUIRE_GST_PLUGINS` set, which is what
    /// installing every plugin group on the Windows runner exists to prevent.
    fn container_available(container: &str) -> bool {
        let elements: &[&str] = match container {
            "mkv" => &["matroskamux", "matroskademux"],
            "mpegts" => &["mpegtsmux", "tsdemux"],
            _ => &["mp4mux", "qtdemux"],
        };
        common::plugins_available(elements)
    }

    /// Which inputs the test actually connects to the recorder.
    #[derive(Clone, Copy, PartialEq)]
    enum Feed {
        VideoOnly,
        AudioOnly,
        Both,
    }

    /// Build a recorder configured for one video and one audio track, wire up
    /// only the inputs named by `feed`, run until EOS, and return the files
    /// written.
    ///
    /// Both tracks are always configured — the point of the test is that
    /// configuring a track the flow never connects must not stop the other
    /// track from recording.
    fn run_recorder(container: &str, feed: Feed, media_root: &Path) -> Vec<PathBuf> {
        let pipeline = gst::Pipeline::new();
        let rec = add_recorder(
            &pipeline,
            "rec",
            media_root,
            &[
                ("container", PropertyValue::String(container.to_string())),
                ("num_video_tracks", PropertyValue::UInt(1)),
                ("num_audio_tracks", PropertyValue::UInt(1)),
            ],
        );

        // Short, deterministic sources. 30 buffers at 30fps = 1s of video,
        // which is several GOPs at key-int-max=10 — enough for splitmuxsink to
        // complete and release at least one GOP if it is not stalled.
        if feed == Feed::VideoOnly || feed == Feed::Both {
            video_source(&pipeline, 30, false)
                .link(&rec.input("video_input_0"))
                .expect("link video into recorder");
        }
        if feed == Feed::AudioOnly || feed == Feed::Both {
            audio_source(&pipeline, 50, false)
                .link(&rec.input("audio_input_0"))
                .expect("link audio into recorder");
        }

        // The hook is what decides which tracks are connected, so skipping it
        // would exercise nothing.
        rec.run_setups();

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline goes to PLAYING");
        // 30 s is generous for ~1 s of content; a stalled splitmuxsink burns all of it.
        let reached_eos = wait_for_eos(&pipeline, Duration::from_secs(30));
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(
            reached_eos,
            "pipeline never reached EOS within 30s (container={}, feed connected={})",
            container,
            match feed {
                Feed::VideoOnly => "video only",
                Feed::AudioOnly => "audio only",
                Feed::Both => "video + audio",
            }
        );

        recordings(media_root, "")
    }

    /// Demux a recording and report which media kinds it contains, as
    /// `(has_video, has_audio)`.
    pub(crate) fn stream_kinds(path: &Path, container: &str) -> (bool, bool) {
        let demux_factory = match container {
            "mkv" => "matroskademux",
            "mpegts" => "tsdemux",
            _ => "qtdemux",
        };

        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("filesrc")
            .property("location", path.to_string_lossy().to_string())
            .build()
            .expect("filesrc");
        let demux = gst::ElementFactory::make(demux_factory)
            .build()
            .unwrap_or_else(|_| panic!("{} available", demux_factory));
        pipeline.add_many([&src, &demux]).unwrap();
        src.link(&demux).expect("filesrc -> demux");

        let found = std::sync::Arc::new(std::sync::Mutex::new((false, false)));
        let found_for_cb = std::sync::Arc::clone(&found);
        let pipeline_weak = pipeline.downgrade();
        demux.connect_pad_added(move |_, pad| {
            let Some(pipeline) = pipeline_weak.upgrade() else {
                return;
            };
            let media = pad
                .current_caps()
                .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
                .unwrap_or_default();
            {
                let mut f = found_for_cb.lock().unwrap();
                if media.starts_with("video/") {
                    f.0 = true;
                } else if media.starts_with("audio/") {
                    f.1 = true;
                }
            }
            // Drain the branch so the file plays through to EOS.
            let sink = gst::ElementFactory::make("fakesink")
                .build()
                .expect("fakesink");
            pipeline.add(&sink).expect("add fakesink");
            sink.sync_state_with_parent().expect("sync fakesink");
            let sink_pad = sink.static_pad("sink").expect("fakesink sink pad");
            let _ = pad.link(&sink_pad);
        });

        // no-more-pads means all streams are known. EOS would mean playing the
        // file through, and does not reliably arrive for every recording these
        // tests produce.
        let all_pads_seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let all_pads_seen_for_cb = std::sync::Arc::clone(&all_pads_seen);
        demux.connect_no_more_pads(move |_| {
            all_pads_seen_for_cb.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        pipeline
            .set_state(gst::State::Playing)
            .expect("demux plays");
        let bus = pipeline.bus().expect("demux bus");
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if all_pads_seen.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
                continue;
            };
            match msg.view() {
                gst::MessageView::Eos(_) => break,
                gst::MessageView::Error(err) => {
                    panic!("demuxing {} failed: {}", path.display(), err.error());
                }
                _ => {}
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();

        let f = *found.lock().unwrap();
        f
    }

    /// Assert the recording exists, is non-empty, and contains exactly the
    /// streams the connected inputs should have produced.
    fn assert_recorded(container: &str, feed: Feed, label: &str) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let files = run_recorder(container, feed, tmp.path());

        assert!(
            !files.is_empty(),
            "{} / {}: splitmuxsink wrote no file at all",
            container,
            label
        );
        for f in &files {
            let len = std::fs::metadata(f).expect("stat recording").len();
            assert!(
                len > 0,
                "{} / {}: recording {} is empty",
                container,
                label,
                f.display()
            );
        }

        let expect_video = feed == Feed::VideoOnly || feed == Feed::Both;
        let expect_audio = feed == Feed::AudioOnly || feed == Feed::Both;
        let (has_video, has_audio) = stream_kinds(&files[0], container);

        assert_eq!(
            has_video,
            expect_video,
            "{} / {}: recording {} video stream (file has video={}, audio={})",
            container,
            label,
            if expect_video {
                "is missing its"
            } else {
                "has an unexpected"
            },
            has_video,
            has_audio
        );
        assert_eq!(
            has_audio,
            expect_audio,
            "{} / {}: recording {} audio stream (file has video={}, audio={})",
            container,
            label,
            if expect_audio {
                "is missing its"
            } else {
                "has an unexpected"
            },
            has_video,
            has_audio
        );
    }

    /// The regression: an audio track is configured but the flow connects only
    /// video. Before the fix, splitmuxsink waited forever on the unfed audio
    /// pad and no file was ever written.
    #[test]
    fn video_only_feed_records_despite_configured_audio_track() {
        if !plugins_available() {
            return;
        }
        for container in ["mp4", "mkv", "mpegts"] {
            if !container_available(container) {
                continue;
            }
            assert_recorded(container, Feed::VideoOnly, "video only");
        }
    }

    /// The mirror case: a video track is configured but the flow connects only
    /// audio.
    #[test]
    fn audio_only_feed_records_despite_configured_video_track() {
        if !plugins_available() {
            return;
        }
        for container in ["mp4", "mkv", "mpegts"] {
            if !container_available(container) {
                continue;
            }
            assert_recorded(container, Feed::AudioOnly, "audio only");
        }
    }

    /// Both tracks connected, so both must end up in the file.
    ///
    /// Catches pads requested too late: `avenc_aac` negotiates caps before
    /// `x264enc`, so a recorder that requests on the caps event loses the video
    /// track. Repeated because that failure is a race — 11 of 12 runs for mp4,
    /// so one green run proves nothing.
    #[test]
    fn both_tracks_fed_records_both_streams() {
        if !plugins_available() {
            return;
        }
        for container in ["mp4", "mkv", "mpegts"] {
            if !container_available(container) {
                continue;
            }
            for attempt in 1..=3 {
                assert_recorded(
                    container,
                    Feed::Both,
                    &format!("video + audio, run {}", attempt),
                );
            }
        }
    }

    /// Drive a recorder through the real `PipelineManager` start path.
    ///
    /// The tests above run the hook themselves, so they would still pass if
    /// `start()` stopped running it at the right moment. This one does not.
    ///
    /// Measured by making each change and rerunning: moving the hook before the
    /// linking pass fails this deterministically; moving it after
    /// `set_state(Playing)` does not, because `set_state` returns before the
    /// encoders negotiate caps. Nothing guards that second direction.
    ///
    /// On Windows it also guards #835: `PipelineManager` hands the block a
    /// canonicalized media path, and a verbatim `\\?\` path there made
    /// `filesink` refuse the recorder's location, so the flow never reached EOS.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recorder_records_when_driven_through_pipeline_start() {
        if !plugins_available() || !container_available("mp4") {
            return;
        }

        let media_root = tempfile::tempdir().expect("tempdir");

        let mut props: HashMap<String, PropertyValue> = HashMap::new();
        props.insert(
            "container".to_string(),
            PropertyValue::String("mp4".to_string()),
        );
        props.insert("num_video_tracks".to_string(), PropertyValue::UInt(1));
        props.insert("num_audio_tracks".to_string(), PropertyValue::UInt(1));
        props.insert(
            "output_dir".to_string(),
            PropertyValue::String("recordings".to_string()),
        );
        props.insert(
            "filename_prefix".to_string(),
            PropertyValue::String("viaflow".to_string()),
        );

        let mut flow = strom_types::Flow::new("recorder_start_path");

        flow.elements.push(strom_types::Element {
            id: "vsrc".to_string(),
            element_type: "videotestsrc".to_string(),
            properties: {
                let mut p = HashMap::new();
                p.insert("num-buffers".to_string(), PropertyValue::Int(30));
                p
            },
            position: [100.0, 100.0].into(),
            pad_properties: HashMap::new(),
        });
        flow.elements.push(strom_types::Element {
            id: "venc".to_string(),
            element_type: "x264enc".to_string(),
            properties: {
                let mut p = HashMap::new();
                p.insert("key-int-max".to_string(), PropertyValue::UInt(10));
                p
            },
            position: [250.0, 100.0].into(),
            pad_properties: HashMap::new(),
        });

        flow.blocks.push(strom_types::BlockInstance {
            id: "rec".to_string(),
            block_definition_id: "builtin.recorder".to_string(),
            name: None,
            properties: props.clone(),
            position: strom_types::block::Position { x: 400.0, y: 100.0 },
            runtime_data: None,
            // From the builder, so the links below do not depend on registry state.
            computed_external_pads: RecorderBuilder.get_external_pads(&props),
        });

        // Both tracks connected: the configuration that loses the caps race if
        // pads are late.
        flow.elements.push(strom_types::Element {
            id: "asrc".to_string(),
            element_type: "audiotestsrc".to_string(),
            properties: {
                let mut p = HashMap::new();
                p.insert("num-buffers".to_string(), PropertyValue::Int(50));
                p
            },
            position: [100.0, 250.0].into(),
            pad_properties: HashMap::new(),
        });
        flow.elements.push(strom_types::Element {
            id: "aenc".to_string(),
            element_type: "avenc_aac".to_string(),
            properties: HashMap::new(),
            position: [250.0, 250.0].into(),
            pad_properties: HashMap::new(),
        });

        flow.links.push(strom_types::Link {
            from: "vsrc:src".to_string(),
            to: "venc:sink".to_string(),
        });
        flow.links.push(strom_types::Link {
            from: "venc:src".to_string(),
            to: "rec:video_in_0".to_string(),
        });
        flow.links.push(strom_types::Link {
            from: "asrc:src".to_string(),
            to: "aenc:sink".to_string(),
        });
        flow.links.push(strom_types::Link {
            from: "aenc:src".to_string(),
            to: "rec:audio_in_0".to_string(),
        });

        // The bus watch is a glib signal watch, so it only dispatches while a
        // main loop runs. The real app has one; a test does not.
        let main_loop = gst::glib::MainLoop::new(None, false);
        let main_loop_thread = {
            let ml = main_loop.clone();
            std::thread::spawn(move || ml.run())
        };

        let events = EventBroadcaster::with_capacity(16);
        let mut event_rx = events.subscribe();

        let mut manager =
            common::manager::build_with(&flow, events, media_root.path().to_path_buf())
                .expect("PipelineManager builds");

        manager.start().expect("pipeline starts");

        // Both sources have num-buffers, so the flow ends on its own.
        // splitmuxsink only finalizes the file on EOS, and an unfinalized mp4 has
        // no moov to demux.
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match event_rx.recv().await {
                    Ok(strom_types::StromEvent::PipelineEos { .. }) => break,
                    Ok(_) => continue,
                    Err(e) => panic!("event stream ended before EOS: {e}"),
                }
            }
        })
        .await
        .expect("pipeline reached EOS within 30s — a splitmuxsink pad for a connected track was not requested in time");

        // Shut down before reading the file back.
        manager.stop().expect("pipeline stops");
        main_loop.quit();
        main_loop_thread.join().expect("main loop thread joins");

        let recorded = recordings(media_root.path(), "")
            .into_iter()
            .next()
            .expect("splitmuxsink wrote no file at all");
        let (has_video, has_audio) = stream_kinds(&recorded, "mp4");
        assert!(has_video, "recording has no video stream");
        assert!(has_audio, "recording has no audio stream");
    }
}

/// The recorder deadlock when one upstream streaming task feeds several
/// `splitmuxsink` sink pads.
///
/// Bug: `splitmuxsink` blocks one input pad's streaming thread while it waits
/// for the other input pads to reach the next GOP boundary — that is how it
/// aligns GOPs across streams. The reference pad (video) waits in
/// `check_completed_gop` until every context reaches the next GOP start;
/// non-reference pads (audio) wait once they catch up to `max_in_running_time`,
/// which only the reference pad advances.
///
/// That mutual blocking is only survivable when the pads are fed by different
/// threads. With `mpegtssrt_input(decode=false) -> recorder` the recorder fed
/// both sink pads from `tsdemux`'s single streaming task, so the pad that
/// blocked held the only thread that could ever unblock it and recording
/// stopped within a packet or two — 0 files, or a single fragment that never
/// closed.
///
/// Fix: a `queue` per leg between the parser and `splitmuxsink`, giving every
/// sink pad its own streaming thread. The test feeds the real recorder the way
/// `mpegtssrt_input(decode=false)` does — one streaming task through `tsdemux`
/// into both inputs, starting once the pipeline is PLAYING, as the live SRT source
/// does (#1439) — and asserts that recording actually completes. Remove the
/// recorder's queues and it stalls until the timeout fires.
mod splitmux_threading {
    use super::*;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    /// Long enough for a healthy run (which finishes in under a second) to
    /// never flake, short enough that a reintroduced deadlock fails promptly.
    const RUN_TIMEOUT: Duration = Duration::from_secs(30);

    /// Fresh pipelines per test run. The stall of #1439 is intermittent, so one
    /// cycle rarely shows it.
    const CYCLES: u32 = 300;

    /// How many of one kind of item passed a pad, and when the first and the
    /// last did, in microseconds since the watch started.
    struct Passed {
        count: AtomicU64,
        first_us: AtomicU64,
        last_us: AtomicU64,
    }

    impl Passed {
        fn new() -> Self {
            Self {
                count: AtomicU64::new(0),
                first_us: AtomicU64::new(u64::MAX),
                last_us: AtomicU64::new(0),
            }
        }

        /// Atomics only: called from a buffer probe.
        fn note(&self, items: u64, epoch: Instant) {
            let now = epoch.elapsed().as_micros() as u64;
            self.first_us.fetch_min(now, Ordering::SeqCst);
            self.last_us.fetch_max(now, Ordering::SeqCst);
            self.count.fetch_add(items, Ordering::SeqCst);
        }

        fn count(&self) -> u64 {
            self.count.load(Ordering::SeqCst)
        }

        fn describe(&self) -> String {
            let count = self.count();
            if count == 0 {
                return "0".to_string();
            }
            format!(
                "{count} (first at {} us, last at {} us)",
                self.first_us.load(Ordering::SeqCst),
                self.last_us.load(Ordering::SeqCst)
            )
        }
    }

    /// The buffers and caps events a probe saw on one pad.
    struct PadCounts {
        buffers: Passed,
        caps: Passed,
    }

    /// Where a watched pad sits between the file source and the recorder.
    #[derive(Clone, Copy, PartialEq)]
    enum Stage {
        DemuxSrc,
        IdentitySink,
        IdentitySrc,
        GuardSink,
        GuardSrc,
    }

    struct WatchedPad {
        stage: Stage,
        track: &'static str,
        label: String,
        pad: gst::glib::WeakRef<gst::Pad>,
        counts: Arc<PadCounts>,
    }

    /// Diagnostic for #1439: what passed each pad between `tsdemux` and the
    /// recorder's caps probes. The pads are held weakly, so the `pad-added`
    /// handler can keep a clone.
    #[derive(Clone)]
    struct Watch {
        epoch: Instant,
        pads: Arc<Mutex<Vec<WatchedPad>>>,
        /// What each identity and its sink pad were like when `tsdemux`'s pad
        /// was about to be linked to it.
        links: Arc<Mutex<Vec<String>>>,
    }

    impl Watch {
        fn new() -> Self {
            Self {
                epoch: Instant::now(),
                pads: Arc::default(),
                links: Arc::default(),
            }
        }

        /// Count the buffers and caps events that pass `pad` from now on. A
        /// probe added after the recorder's own caps probe on the same pad
        /// counts a caps event only once that probe has returned.
        fn pad(&self, stage: Stage, track: &'static str, label: &str, pad: &gst::Pad) {
            let counts = Arc::new(PadCounts {
                buffers: Passed::new(),
                caps: Passed::new(),
            });
            let probe_counts = Arc::clone(&counts);
            let epoch = self.epoch;
            pad.add_probe(
                gst::PadProbeType::BUFFER
                    | gst::PadProbeType::BUFFER_LIST
                    | gst::PadProbeType::EVENT_DOWNSTREAM,
                move |_pad, info| {
                    match info.data.as_ref() {
                        Some(gst::PadProbeData::Buffer(_)) => probe_counts.buffers.note(1, epoch),
                        Some(gst::PadProbeData::BufferList(list)) => {
                            probe_counts.buffers.note(list.len() as u64, epoch)
                        }
                        Some(gst::PadProbeData::Event(event))
                            if event.type_() == gst::EventType::Caps =>
                        {
                            probe_counts.caps.note(1, epoch)
                        }
                        _ => {}
                    }
                    gst::PadProbeReturn::Ok
                },
            );
            if let Ok(mut pads) = self.pads.lock() {
                pads.push(WatchedPad {
                    stage,
                    track,
                    label: label.to_string(),
                    pad: pad.downgrade(),
                    counts,
                });
            }
        }

        /// Record whether `identity` can take data at the moment a `tsdemux`
        /// pad is linked to its `sink` pad. A pad that is not active is
        /// flushing, and refuses what is pushed into it.
        fn note_link(&self, track: &str, identity: &gst::Element, sink: &gst::Pad) {
            let (result, current, pending) = identity.state(gst::ClockTime::ZERO);
            let note = format!(
                "#1439: at link time: {track} identity {current:?} (pending {pending:?}, \
                 result {result:?}), sink pad active={} flushing={}\n",
                sink.is_active(),
                sink.pad_flags().contains(gst::PadFlags::FLUSHING)
            );
            if let Ok(mut links) = self.links.lock() {
                links.push(note);
            }
        }

        /// The watched pad of `track` at `stage`, and what passed it.
        fn watched(&self, stage: Stage, track: &str) -> Option<(gst::Pad, Arc<PadCounts>)> {
            let pads = self.pads.lock().ok()?;
            let watched = pads.iter().find(|w| w.stage == stage && w.track == track)?;
            Some((watched.pad.upgrade()?, Arc::clone(&watched.counts)))
        }

        /// Which of the ways to stall this was, then every watched pad. Taken
        /// while the pipeline still runs: Null drops the sticky events.
        fn report(&self, pipeline: &gst::Pipeline) -> String {
            let sink_locked = pipeline
                .by_name(&format!("rec:{SPLITMUXSINK_SUFFIX}"))
                .map(|sink| sink.is_locked_state());
            let Ok(pads) = self.pads.lock() else {
                return "#1439: the list of watched pads is poisoned\n".to_string();
            };
            let mut report = format!("#1439: splitmuxsink locked={sink_locked:?}\n");
            if let Ok(links) = self.links.lock() {
                report.extend(links.iter().map(String::as_str));
            }

            let demux_buffers: u64 = pads
                .iter()
                .filter(|w| w.stage == Stage::DemuxSrc)
                .map(|w| w.counts.buffers.count())
                .sum();
            if demux_buffers == 0 {
                report.push_str("#1439: tsdemux pushed no buffer\n");
            }
            for sink in pads.iter().filter(|w| w.stage == Stage::GuardSink) {
                if sink.counts.caps.count() == 0 {
                    report.push_str(&format!("#1439: no caps reached {}\n", sink.label));
                }
            }
            for src in pads.iter().filter(|w| w.stage == Stage::GuardSrc) {
                let linked = src.pad.upgrade().is_some_and(|pad| pad.is_linked());
                let what = match (linked, sink_locked) {
                    (false, _) => "is not linked onward",
                    (true, Some(true)) => "is linked onward, yet the sink is still locked",
                    (true, _) => "is linked onward",
                };
                report.push_str(&format!("#1439: {} {what}\n", src.label));
            }

            for watched in pads.iter() {
                report.push_str(&format!(
                    "  {}: buffers {}, caps events {}\n",
                    watched.label,
                    watched.counts.buffers.describe(),
                    watched.counts.caps.describe()
                ));
                let Some(pad) = watched.pad.upgrade() else {
                    report.push_str("    pad is gone\n");
                    continue;
                };
                let Some(element) = pad.parent_element() else {
                    report.push_str("    pad has no element\n");
                    continue;
                };
                report.push_str(&describe_pad(&element, &pad));
                let peer = pad
                    .peer()
                    .and_then(|peer| peer.parent_element())
                    .map(|peer| peer.name().to_string());
                report.push_str(&format!("    peer element: {peer:?}\n"));
            }
            report
        }

        /// A count of zero in a report only means something if the probes see
        /// what a healthy run sends, so every healthy cycle checks that they do.
        fn assert_saw_media(&self, cycle: u32) {
            let pads = self.pads.lock().expect("watched pads");
            // Two tracks, each watched at the five stages.
            assert_eq!(pads.len(), 10, "cycle {cycle}: watched pads");
            for watched in pads.iter() {
                assert!(
                    watched.counts.buffers.count() > 0 && watched.counts.caps.count() > 0,
                    "cycle {cycle}: the probe on {} saw buffers {}, caps events {}",
                    watched.label,
                    watched.counts.buffers.describe(),
                    watched.counts.caps.describe()
                );
            }
        }
    }

    /// Write a 5 s MPEG-TS file carrying H.264 video and AAC audio.
    fn write_test_transport_stream(path: &Path) {
        let pipeline = gst::Pipeline::new();
        let video = video_source(&pipeline, 150, false);
        let audio = audio_source(&pipeline, 240, false);
        let video_parse = gst::ElementFactory::make("h264parse")
            .build()
            .expect("h264parse");
        let audio_parse = gst::ElementFactory::make("aacparse")
            .build()
            .expect("aacparse");
        let mux = gst::ElementFactory::make("mpegtsmux")
            .build()
            .expect("mpegtsmux");
        let sink = gst::ElementFactory::make("filesink")
            .property("location", path.to_str().expect("temp path is valid UTF-8"))
            .build()
            .expect("filesink");
        pipeline
            .add_many([&video_parse, &audio_parse, &mux, &sink])
            .unwrap();
        gst::Element::link_many([&video, &video_parse, &mux]).unwrap();
        gst::Element::link_many([&audio, &audio_parse, &mux]).unwrap();
        mux.link(&sink).unwrap();

        pipeline
            .set_state(gst::State::Playing)
            .expect("source pipeline plays");
        let reached_eos = wait_for_eos(&pipeline, RUN_TIMEOUT);
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(reached_eos, "writing the source transport stream timed out");
    }

    /// A recorder fed by a single demuxer streaming task must record both legs
    /// to completion. Without its queue per leg the two `splitmuxsink` sink
    /// pads deadlock on that shared thread and this times out. Repeated on
    /// fresh pipelines; a timeout says what passed each pad (#1439).
    #[test]
    fn records_video_and_audio_from_a_single_demux_thread() {
        if !plugins_available() {
            return;
        }

        for cycle in 1..=CYCLES {
            record_from_a_single_demux_thread(cycle);
        }
    }

    /// A new transport stream, and a pipeline that feeds it through `tsdemux`
    /// and one `identity` per track into a recorder.
    struct Rig {
        pipeline: gst::Pipeline,
        src: gst::Element,
        demux: gst::Element,
        video_out: gst::Element,
        watch: Watch,
        _recorder: Recorder,
    }

    impl Rig {
        /// Built up to the element-setup hooks, and still in NULL.
        fn new(dir: &Path) -> Self {
            let ts_path = dir.join("source.ts");
            write_test_transport_stream(&ts_path);

            let pipeline = gst::Pipeline::new();
            let rec = add_recorder(
                &pipeline,
                "rec",
                dir,
                &[
                    ("container", PropertyValue::String("mp4".into())),
                    ("num_video_tracks", PropertyValue::UInt(1)),
                    ("num_audio_tracks", PropertyValue::UInt(1)),
                    // Split partway through so a healthy run yields several
                    // fragments; a run that stalls after the first GOP yields
                    // zero or one.
                    ("max_size_time_secs", PropertyValue::UInt(2)),
                ],
            );

            let src = gst::ElementFactory::make("filesrc")
                .property("location", ts_path.to_str().expect("path is valid UTF-8"))
                .build()
                .expect("filesrc");
            let demux = gst::ElementFactory::make("tsdemux")
                .build()
                .expect("tsdemux");
            // The passthrough outputs of mpegtssrt_input: plain identities, no
            // queue.
            let video_out = gst::ElementFactory::make("identity")
                .build()
                .expect("identity");
            let audio_out = gst::ElementFactory::make("identity")
                .build()
                .expect("identity");
            pipeline
                .add_many([&src, &demux, &video_out, &audio_out])
                .unwrap();
            src.link(&demux).unwrap();
            video_out.link(&rec.input("video_input_0")).unwrap();
            audio_out.link(&rec.input("audio_input_0")).unwrap();

            let watch = Watch::new();
            for (track, identity, input) in [
                ("video", &video_out, "video_input_0"),
                ("audio", &audio_out, "audio_input_0"),
            ] {
                let guard = rec.input(input);
                for (stage, name, element, pad) in [
                    (Stage::IdentitySink, "identity", identity, "sink"),
                    (Stage::IdentitySrc, "identity", identity, "src"),
                    (Stage::GuardSink, "guard", &guard, "sink"),
                    (Stage::GuardSrc, "guard", &guard, "src"),
                ] {
                    watch.pad(
                        stage,
                        track,
                        &format!("{track} {name} {pad} pad"),
                        &element.static_pad(pad).expect("static pad"),
                    );
                }
            }

            let video_weak = video_out.downgrade();
            let audio_weak = audio_out.downgrade();
            let demux_watch = watch.clone();
            demux.connect_pad_added(move |_demux, pad| {
                let media_type = pad
                    .current_caps()
                    .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
                    .unwrap_or_default();
                let (track, target) = if media_type.starts_with("video/") {
                    ("video", video_weak.upgrade())
                } else if media_type.starts_with("audio/") {
                    ("audio", audio_weak.upgrade())
                } else {
                    return;
                };
                // Before the link, so the first push is counted.
                let label = format!("tsdemux {} pad", pad.name());
                demux_watch.pad(Stage::DemuxSrc, track, &label, pad);
                // A failed link leaves that track unfed, which fails the test
                // at the EOS wait; panicking here would be on a streaming
                // thread.
                let Some(identity) = target else { return };
                if let Some(sink) = identity.static_pad("sink") {
                    demux_watch.note_link(track, &identity, &sink);
                    let _ = pad.link(&sink);
                }
            });

            rec.run_setups();

            Self {
                pipeline,
                src,
                demux,
                video_out,
                watch,
                _recorder: rec,
            }
        }
    }

    /// The cause of #1439: `filesrc` is not live, so `tsdemux` can push while
    /// the pipeline is still changing state. An identity that is not yet active
    /// then refuses the push as flushing, and `tsdemux` stops its one streaming
    /// task without an error. Here the video identity is held in NULL, so that
    /// this happens every time.
    #[test]
    fn an_identity_short_of_paused_stops_the_demuxer_before_the_recorder() {
        if !plugins_available() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let rig = Rig::new(tmp.path());
        rig.video_out.set_locked_state(true);
        rig.pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");

        let deadline = Instant::now() + RUN_TIMEOUT;
        let last_flow = loop {
            let last_flow = rig
                .watch
                .watched(Stage::DemuxSrc, "video")
                .map(|(pad, _)| pad.last_flow_result());
            if last_flow == Some(Err(gst::FlowError::Flushing)) || Instant::now() >= deadline {
                break last_flow;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let report = rig.watch.report(&rig.pipeline);
        let (_, identity_sink) = rig
            .watch
            .watched(Stage::IdentitySink, "video")
            .expect("video identity sink pad");
        let (_, guard_sink) = rig
            .watch
            .watched(Stage::GuardSink, "video")
            .expect("video guard sink pad");
        rig.pipeline.set_state(gst::State::Null).unwrap();
        let _ = writeln!(std::io::stderr(), "{report}");

        assert_eq!(
            last_flow,
            Some(Err(gst::FlowError::Flushing)),
            "the video demux pad was not refused:\n{report}"
        );
        assert_eq!(identity_sink.buffers.count(), 0, "{report}");
        assert_eq!(guard_sink.buffers.count(), 0, "{report}");
        assert_eq!(guard_sink.caps.count(), 0, "{report}");
        for needle in [
            "at link time: video identity Null",
            "sink pad active=false flushing=true",
        ] {
            assert!(
                report.contains(needle),
                "report lacks {needle:?}:\n{report}"
            );
        }
    }

    /// One cycle: a new transport stream, pipeline and recorder.
    fn record_from_a_single_demux_thread(cycle: u32) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let rig = Rig::new(tmp.path());
        let pipeline = &rig.pipeline;
        let watch = &rig.watch;

        // No data until every element downstream is active, as with the live
        // SRT source of the block this copies: a file source started with the
        // pipeline can push into an identity that still refuses it (#1439).
        // tsdemux is held too: it reads a file in pull mode, starting the
        // source's pad itself, so holding filesrc alone does not hold the data.
        rig.demux.set_locked_state(true);
        rig.src.set_locked_state(true);
        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        let (_, current, _) = pipeline.state(gst::ClockTime::from_seconds(15));
        assert_eq!(current, gst::State::Playing, "cycle {cycle}: before data");
        let demux_sink = rig.demux.static_pad("sink").expect("tsdemux sink pad");
        assert!(
            !demux_sink.is_active(),
            "cycle {cycle}: tsdemux is not held: its sink pad is active before the release, so it \
             can read the file while downstream is not ready (#1439)"
        );
        rig.src.set_locked_state(false);
        rig.src
            .sync_state_with_parent()
            .expect("start the file source");
        rig.demux.set_locked_state(false);
        rig.demux
            .sync_state_with_parent()
            .expect("start the demuxer");
        let failure = wait_for_eos_report(pipeline, RUN_TIMEOUT)
            .err()
            .map(|report| format!("{}{report}", watch.report(pipeline)));
        pipeline.set_state(gst::State::Null).unwrap();
        if let Some(failure) = failure {
            let _ = writeln!(
                std::io::stderr(),
                "cycle {cycle}/{CYCLES}: timed out waiting for EOS after {RUN_TIMEOUT:?}\n{failure}"
            );
            panic!(
                "cycle {cycle}/{CYCLES}: recording from a single demux thread timed out waiting \
                 for EOS"
            );
        }
        watch.assert_saw_media(cycle);

        // A healthy 5s recording split every 2s yields multiple non-empty fragments.
        let files = recordings(tmp.path(), "rec");
        assert!(
            files.len() >= 2,
            "cycle {cycle}: expected several recorded fragments, got {:?}",
            files
        );
        assert!(
            total_bytes(&files) > 0,
            "cycle {cycle}: recorded fragments were empty"
        );
    }
}

/// A recorder whose input carries its first buffer after the flow is PLAYING —
/// a guest joining an empty mixer channel — must not report the flow as PAUSED.
///
/// The recorder's `splitmuxsink` is locked until the first caps, then brought in
/// with `sync_state_with_parent()`. The sink is async, so without
/// `async-handling` its ASYNC_START reaches the pipeline, which drops to PAUSED
/// until the sink prerolls and then returns to PLAYING. Strom broadcasts each of
/// those as `FlowStateChanged`, so clients saw a Paused event on every late join.
/// The media is not disturbed; only the reported state flips.
///
/// The tests watch the pipeline's own STATE_CHANGED messages after it reached
/// PLAYING. Remove `async-handling` from the recorder and they report
/// `Paused->Paused` / `Paused->Playing` changes and fail.
mod late_first_data {
    use super::*;

    /// How long the input is held back after the pipeline reached PLAYING.
    const HOLD_BACK: Duration = Duration::from_millis(1500);

    /// Run a flow whose recorder `rec_late` gets its first event and buffer
    /// `HOLD_BACK` after PLAYING, optionally next to a recorder `rec_idle` that
    /// never gets data. Returns the pipeline state changes seen after PLAYING
    /// that left it in PAUSED, whether the run ended, the files `rec_late` wrote,
    /// and the other bus messages seen while waiting.
    ///
    /// The run ends on pipeline EOS when `rec_late` is alone. Next to `rec_idle`
    /// the pipeline can never post EOS: the idle recorder's live `appsrc` sends
    /// none and its sink is locked in NULL. There the run ends when `rec_late`'s
    /// `splitmuxsink` posts `splitmuxsink-fragment-closed`, after the late
    /// branch's own source ran out and sent EOS (60 buffers, 2 s) through the
    /// encoder into the recorder.
    fn run(
        media_root: &Path,
        with_idle_recorder: bool,
    ) -> (Vec<String>, bool, Vec<PathBuf>, Vec<String>) {
        let pipeline = gst::Pipeline::new();
        let late = add_mp4_recorder(&pipeline, "rec_late", media_root, 1, 0);
        let enc = video_source(&pipeline, 60, true);
        enc.link(&late.input("video_input_0"))
            .expect("link video into recorder");
        late.run_setups();
        if with_idle_recorder {
            let idle = add_mp4_recorder(&pipeline, "rec_idle", media_root, 1, 0);
            feed_nothing(&pipeline, &idle.input("video_input_0"));
            idle.run_setups();
        }

        // Hold back everything, stream-start and caps included: the recorder
        // activates its sink on the first caps, which must come after PLAYING.
        let enc_src = enc.static_pad("src").expect("encoder src pad");
        let mut probe = enc_src.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
            gst::PadProbeReturn::Ok
        });
        assert!(probe.is_some(), "could not block the encoder output");

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline accepts PLAYING");
        assert_reached_playing(
            pipeline.state(gst::ClockTime::from_seconds(15)),
            "a recorder whose input is held back",
        );

        let bus = pipeline.bus().expect("pipeline has a bus");
        // Everything up to PLAYING is expected; only what follows is the bug.
        while let Some(msg) = bus.pop() {
            if let gst::MessageView::Error(err) = msg.view() {
                panic!("pipeline error while starting: {}", err.error());
            }
        }

        let mut paused: Vec<String> = Vec::new();
        // Every message but the pipeline's own state changes, so a run that
        // never reaches EOS says what it did see instead.
        let mut seen: Vec<String> = Vec::new();
        let started = Instant::now();
        let mut released = false;
        let mut ended = false;
        let late_sink_name = format!("rec_late:{SPLITMUXSINK_SUFFIX}");
        let deadline = started + Duration::from_secs(30);
        while Instant::now() < deadline && !ended {
            if let Some(id) = probe.take_if(|_| started.elapsed() >= HOLD_BACK) {
                enc_src.remove_probe(id);
                released = true;
            }
            let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(50)) else {
                continue;
            };
            match msg.view() {
                gst::MessageView::StateChanged(sc)
                    if msg.src().is_some_and(|s| s.is::<gst::Pipeline>()) =>
                {
                    if sc.current() == gst::State::Paused {
                        paused.push(format!(
                            "{}ms {:?}->{:?} (pending {:?})",
                            started.elapsed().as_millis(),
                            sc.old(),
                            sc.current(),
                            sc.pending()
                        ));
                    }
                }
                gst::MessageView::Eos(_) if !with_idle_recorder => ended = true,
                gst::MessageView::Element(el)
                    if with_idle_recorder
                        && el
                            .structure()
                            .is_some_and(|s| s.name() == "splitmuxsink-fragment-closed")
                        && msg
                            .src()
                            .is_some_and(|s| s.name().as_str() == late_sink_name) =>
                {
                    ended = true
                }
                gst::MessageView::Error(err) => panic!(
                    "pipeline error from {:?}: {} ({:?})",
                    err.src().map(|s| s.path_string()),
                    err.error(),
                    err.debug()
                ),
                _ => seen.push(format!(
                    "{}ms {:?} from {:?}",
                    started.elapsed().as_millis(),
                    msg.type_(),
                    msg.src().map(|s| s.path_string())
                )),
            }
        }
        assert!(released, "the input was never released");

        let files = recordings(media_root, "rec_late");
        pipeline
            .set_state(gst::State::Null)
            .expect("pipeline to NULL");
        (paused, ended, files, seen)
    }

    fn assert_late_join_is_quiet(with_idle_recorder: bool) {
        if !plugins_available() || !common::plugins_available(&["qtdemux", "mp4mux"]) {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let media_root = tmp.path();

        let (paused, ended, files, seen) = run(media_root, with_idle_recorder);

        assert!(
            paused.is_empty(),
            "the pipeline went back to PAUSED after PLAYING when a recorder's first buffer \
             arrived: {paused:?}"
        );
        assert!(
            ended,
            "the run did not end within 30s (idle recorder: {with_idle_recorder}; waiting for \
             pipeline EOS, or with an idle recorder for the late recorder's fragment to \
             close); other bus messages seen: {seen:#?}"
        );
        assert!(
            total_bytes(&files) > 0,
            "the late recorder wrote nothing; files present: {:?}",
            recordings(media_root, "")
        );
        // Counterpart: absorbing the sink's async state change must not
        // leave a file that does not play.
        let (has_video, _) = super::unfed_track::stream_kinds(&files[0], "mp4");
        assert!(has_video, "the recording has no video stream: {files:?}");
        if with_idle_recorder {
            assert_eq!(
                total_bytes(&recordings(media_root, "rec_idle")),
                0,
                "the recorder with no data wrote content"
            );
        }
    }

    /// One recorder, first buffer 1.5 s after PLAYING.
    #[test]
    fn late_first_buffer_does_not_pause_the_pipeline() {
        assert_late_join_is_quiet(false);
    }

    /// The live-show case: a second recorder never gets data, and the first
    /// one's late input must still not pause the flow.
    #[test]
    fn late_first_buffer_next_to_a_recorder_without_data_does_not_pause_the_pipeline() {
        assert_late_join_is_quiet(true);
    }
}

/// `compact_mp4` (#1626): an MP4 for a recording that ends with EOS holds no
/// reserved header space, and the default keeps it.
///
/// The two tests record the same clip and read the same boxes, so the default
/// test is the proof that the reader tells a reserved file from a compact one:
/// without the property's code, the compact test sees what the default sees.
mod compact_mp4 {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A `free` box above this is reserved space. Compact files have none, or
    /// a few bytes of padding.
    const SMALL_FREE_BOX_BYTES: u64 = 4096;

    /// The default reservation is hours of header, tens of megabytes. Anything
    /// over this is that reservation and not padding.
    const RESERVED_FREE_BOX_MIN_BYTES: u64 = 1024 * 1024;

    /// Record 1 s of video and audio to MP4 with `compact_mp4` as given, end
    /// with EOS, and return the file.
    fn record_mp4(compact_mp4: Option<bool>, media_root: &Path) -> PathBuf {
        let pipeline = gst::Pipeline::new();
        let mut props = vec![
            ("container", PropertyValue::String("mp4".to_string())),
            ("num_video_tracks", PropertyValue::UInt(1)),
            ("num_audio_tracks", PropertyValue::UInt(1)),
        ];
        if let Some(on) = compact_mp4 {
            props.push(("compact_mp4", PropertyValue::Bool(on)));
        }
        let rec = add_recorder(&pipeline, "rec", media_root, &props);
        video_source(&pipeline, 30, false)
            .link(&rec.input("video_input_0"))
            .expect("link video into recorder");
        audio_source(&pipeline, 50, false)
            .link(&rec.input("audio_input_0"))
            .expect("link audio into recorder");
        rec.run_setups();

        pipeline
            .set_state(gst::State::Playing)
            .expect("pipeline goes to PLAYING");
        let reached_eos = wait_for_eos(&pipeline, Duration::from_secs(30));
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(reached_eos, "pipeline never reached EOS within 30s");

        let mut files = recordings(media_root, "");
        assert_eq!(files.len(), 1, "expected one recording, got {files:?}");
        files.remove(0)
    }

    /// The top-level boxes of an ISO BMFF file as `(type, size in bytes)`, in
    /// file order. Reads headers only, so a file with a large `free` box costs
    /// a few seeks, not its size.
    fn top_level_boxes(path: &Path) -> Vec<(String, u64)> {
        let mut file = std::fs::File::open(path).expect("open recording");
        let total = file.metadata().expect("stat recording").len();
        let mut boxes = Vec::new();
        let mut pos = 0u64;
        while pos < total {
            file.seek(SeekFrom::Start(pos)).expect("seek to box");
            let mut header = [0u8; 8];
            file.read_exact(&mut header).expect("read box header");
            let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
            let kind = String::from_utf8_lossy(&header[4..8]).to_string();
            let size = match size32 {
                // 64-bit largesize follows the type.
                1 => {
                    let mut large = [0u8; 8];
                    file.read_exact(&mut large).expect("read largesize");
                    u64::from_be_bytes(large)
                }
                // The box runs to the end of the file.
                0 => total - pos,
                n => u64::from(n),
            };
            assert!(
                size >= 8 && pos + size <= total,
                "box {kind:?} at {pos} claims {size} bytes in a file of {total}"
            );
            boxes.push((kind, size));
            pos += size;
        }
        boxes
    }

    fn largest_free_box(boxes: &[(String, u64)]) -> u64 {
        boxes
            .iter()
            .filter(|(kind, _)| kind == "free")
            .map(|(_, size)| *size)
            .max()
            .unwrap_or(0)
    }

    fn box_index(boxes: &[(String, u64)], kind: &str) -> usize {
        boxes
            .iter()
            .position(|(k, _)| k == kind)
            .unwrap_or_else(|| panic!("no top-level {kind} box in {boxes:?}"))
    }

    /// Push the whole file through `appsrc ! qtdemux ! fakesink`. appsrc is not
    /// seekable, so qtdemux runs in push mode, as it does behind a URL that
    /// does not answer range requests. Panics on a bus error; returns how many
    /// streams qtdemux exposed.
    fn demux_in_push_mode(path: &Path) -> usize {
        let bytes = std::fs::read(path).expect("read recording");

        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("appsrc")
            .property("caps", gst::Caps::builder("video/quicktime").build())
            .property("max-bytes", 0u64)
            .build()
            .expect("appsrc");
        let demux = gst::ElementFactory::make("qtdemux")
            .build()
            .expect("qtdemux");
        pipeline.add_many([&src, &demux]).unwrap();
        src.link(&demux).expect("appsrc -> qtdemux");

        let streams = Arc::new(AtomicUsize::new(0));
        let streams_for_cb = Arc::clone(&streams);
        let pipeline_weak = pipeline.downgrade();
        demux.connect_pad_added(move |_, pad| {
            let Some(pipeline) = pipeline_weak.upgrade() else {
                return;
            };
            streams_for_cb.fetch_add(1, Ordering::SeqCst);
            let sink = gst::ElementFactory::make("fakesink")
                .property("sync", false)
                .build()
                .expect("fakesink");
            pipeline.add(&sink).expect("add fakesink");
            sink.sync_state_with_parent().expect("sync fakesink");
            let sink_pad = sink.static_pad("sink").expect("fakesink sink pad");
            let _ = pad.link(&sink_pad);
        });

        pipeline
            .set_state(gst::State::Playing)
            .expect("demux pipeline plays");
        let appsrc = src
            .dynamic_cast::<gstreamer_app::AppSrc>()
            .expect("appsrc is an AppSrc");
        for chunk in bytes.chunks(64 * 1024) {
            appsrc
                .push_buffer(gst::Buffer::from_slice(chunk.to_vec()))
                .expect("push file bytes");
        }
        appsrc.end_of_stream().expect("end of stream");

        let bus = pipeline.bus().expect("demux bus");
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut reached_eos = false;
        while Instant::now() < deadline {
            let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
                continue;
            };
            match msg.view() {
                gst::MessageView::Eos(_) => {
                    reached_eos = true;
                    break;
                }
                gst::MessageView::Error(err) => panic!(
                    "qtdemux in push mode failed on {}: {} ({:?})",
                    path.display(),
                    err.error(),
                    err.debug()
                ),
                _ => {}
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(reached_eos, "qtdemux never reached EOS within 30s");
        streams.load(Ordering::SeqCst)
    }

    fn mp4_available() -> bool {
        plugins_available() && common::plugins_available(&["mp4mux", "qtdemux"])
    }

    /// With `compact_mp4` on: no large `free` box, `moov` ahead of `mdat`, and
    /// the file demuxes in push mode to EOS with both streams.
    #[test]
    fn compact_mp4_has_no_reserved_space_and_demuxes_in_push_mode() {
        if !mp4_available() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = record_mp4(Some(true), tmp.path());
        let boxes = top_level_boxes(&file);

        assert!(
            largest_free_box(&boxes) <= SMALL_FREE_BOX_BYTES,
            "compact MP4 holds a free box of {} bytes: {boxes:?}",
            largest_free_box(&boxes)
        );
        assert!(
            box_index(&boxes, "moov") < box_index(&boxes, "mdat"),
            "compact MP4 does not start with its moov: {boxes:?}"
        );
        assert_eq!(
            demux_in_push_mode(&file),
            2,
            "qtdemux should expose the video and the audio stream"
        );
    }

    /// The counterpart, and what makes the test above fail without the
    /// property's code: the same clip with the property unset or off keeps the
    /// reserved header as a large `free` box, so the reader can tell the two
    /// apart.
    #[test]
    fn default_mp4_keeps_the_reserved_free_box() {
        if !mp4_available() {
            return;
        }
        for compact_mp4 in [None, Some(false)] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let file = record_mp4(compact_mp4, tmp.path());
            let boxes = top_level_boxes(&file);
            assert!(
                largest_free_box(&boxes) > RESERVED_FREE_BOX_MIN_BYTES,
                "compact_mp4 {compact_mp4:?}: expected the reserved free box, got {boxes:?}"
            );
        }
    }
}
