//! A demuxer that reads a source that is not live can push into its dynamic
//! link's target while the flow is still starting. A target that is not yet
//! active refuses the push as flushing, `tsdemux` stops its one streaming task
//! without an error, and the flow stays up with no data (#2203).
//!
//! The flow here is built and started through `PipelineManager`: raw `filesrc`
//! and `tsdemux` elements whose dynamic pads link to a `builtin.recorder`
//! block. Nothing holds the source or a target back, so what is tested is what
//! the product's start path does.

use crate::common;
use crate::recorder;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use recorder::{audio_source, play_to_eos, recordings, video_source};
use strom::blocks::builtin::recorder::RecorderBuilder;
use strom::blocks::BlockBuilder;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::{PropertyValue, StromEvent};
use tokio::sync::broadcast::error::RecvError;

/// Fresh flows per test run. The stall depends on the order the elements are
/// activated in and on timing, so one cycle may not show it. A healthy cycle
/// is expected to take a second or two, which puts the test at 1 to 2 minutes.
const CYCLES: u32 = 60;

/// How long a flow may take to reach the end of its 5 s file, which it reads as
/// fast as it can.
const EOS_TIMEOUT: Duration = Duration::from_secs(30);

/// Past [`EOS_TIMEOUT`] and the check of the recording, for the calls with no
/// timeout of their own (`start`, `stop`).
const CYCLE_TIMEOUT: Duration = Duration::from_secs(90);

/// The pads `tsdemux` adds for the file of [`write_transport_stream`], and the
/// element of the recorder block each one has to end up linked to.
const EXPECTED_LINKS: [(&str, &str); 2] = [
    ("video_0_0041", "rec:video_input_0"),
    ("audio_0_0042", "rec:audio_input_0"),
];

/// A pad `tsdemux` added, as it was once the flow's own `pad-added` handler had
/// run, which is before the first push.
struct DemuxPad {
    name: String,
    peer: String,
    peer_at_link: String,
    pad: gst::glib::WeakRef<gst::Pad>,
}

/// Write a 5 s MPEG-TS file with H.264 video on PID 0x41 and AAC audio on PID
/// 0x42. The PIDs are set, because `tsdemux` names its pads after them.
fn write_transport_stream(path: &Path) {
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
    video.link(&video_parse).unwrap();
    audio.link(&audio_parse).unwrap();
    video_parse
        .link_pads(Some("src"), &mux, Some("sink_65"))
        .expect("video into mpegtsmux");
    audio_parse
        .link_pads(Some("src"), &mux, Some("sink_66"))
        .expect("audio into mpegtsmux");
    mux.link(&sink).unwrap();
    play_to_eos(&pipeline);
}

/// `filesrc ! tsdemux` with both of the demuxer's pads linked to a recorder
/// block.
fn recorder_flow(ts_path: &Path) -> strom_types::Flow {
    let mut props: HashMap<String, PropertyValue> = HashMap::new();
    for (name, value) in [
        ("container", "mp4"),
        ("output_dir", "recordings"),
        ("filename_prefix", "dynamic"),
    ] {
        props.insert(name.to_string(), PropertyValue::String(value.to_string()));
    }
    props.insert("num_video_tracks".to_string(), PropertyValue::UInt(1));
    props.insert("num_audio_tracks".to_string(), PropertyValue::UInt(1));

    let mut flow = strom_types::Flow::new("dynamic_link_start");
    flow.elements.push(strom_types::Element {
        id: "src".to_string(),
        element_type: "filesrc".to_string(),
        properties: HashMap::from([(
            "location".to_string(),
            PropertyValue::String(ts_path.to_string_lossy().to_string()),
        )]),
        position: [100.0, 100.0].into(),
        pad_properties: HashMap::new(),
    });
    flow.elements.push(strom_types::Element {
        id: "demux".to_string(),
        element_type: "tsdemux".to_string(),
        properties: HashMap::new(),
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
        computed_external_pads: RecorderBuilder.get_external_pads(&props),
    });

    let mut link = |from: String, to: &str| {
        flow.links.push(strom_types::Link {
            from,
            to: to.to_string(),
        });
    };
    link("src:src".to_string(), "demux:sink");
    link(format!("demux:{}", EXPECTED_LINKS[0].0), "rec:video_in_0");
    link(format!("demux:{}", EXPECTED_LINKS[1].0), "rec:audio_in_0");
    flow
}

/// Note every pad `tsdemux` adds. Connected after the manager is built, so this
/// runs after the handler that links the pad.
fn watch_demux_pads(manager: &PipelineManager) -> Arc<Mutex<Vec<DemuxPad>>> {
    let seen: Arc<Mutex<Vec<DemuxPad>>> = Arc::default();
    let seen_by_handler = Arc::clone(&seen);
    let demux = manager
        .pipeline()
        .by_name("demux")
        .expect("the flow has a demuxer");
    demux.connect_pad_added(move |_, pad| {
        let peer = pad.peer();
        let element = peer.as_ref().and_then(|p| p.parent_element());
        let (peer_name, peer_at_link) = match (&peer, &element) {
            (Some(peer), Some(element)) => {
                let (result, current, pending) = element.state(gst::ClockTime::ZERO);
                (
                    element.name().to_string(),
                    format!(
                        "sink pad active={} flushing={}, element {current:?} \
                         (pending {pending:?}, result {result:?})",
                        peer.is_active(),
                        peer.pad_flags().contains(gst::PadFlags::FLUSHING)
                    ),
                )
            }
            _ => ("nothing".to_string(), "not linked".to_string()),
        };
        // No panic on a streaming thread: a poisoned list loses the note.
        if let Ok(mut pads) = seen_by_handler.lock() {
            pads.push(DemuxPad {
                name: pad.name().to_string(),
                peer: peer_name,
                peer_at_link,
                pad: pad.downgrade(),
            });
        }
    });
    seen
}

/// What stalled: how each demuxer pad was linked and its last flow result, then
/// every element and pad. Taken while the pipeline still runs.
fn stall_report(pipeline: &gst::Pipeline, demux_pads: &[DemuxPad]) -> String {
    let mut report = String::new();
    if demux_pads.is_empty() {
        report.push_str("tsdemux added no pad\n");
    }
    for seen in demux_pads {
        let last_flow = seen.pad.upgrade().map(|pad| pad.last_flow_result());
        if last_flow == Some(Err(gst::FlowError::Flushing)) {
            report.push_str(&format!(
                "STALL: tsdemux was refused as flushing on {} (#2203)\n",
                seen.name
            ));
        }
        report.push_str(&format!(
            "demux pad {} -> {}: last_flow={last_flow:?}; at link time: {}\n",
            seen.name, seen.peer, seen.peer_at_link
        ));
    }
    let (_, current, pending) = pipeline.state(gst::ClockTime::ZERO);
    report.push_str(&format!("pipeline: {current:?} (pending {pending:?})\n"));
    for element in pipeline.iterate_recurse().into_iter().flatten() {
        let (result, current, pending) = element.state(gst::ClockTime::ZERO);
        report.push_str(&format!(
            "  {}: {current:?} (pending {pending:?}) result={result:?} locked={}\n",
            element.name(),
            element.is_locked_state()
        ));
        for pad in element.pads() {
            report.push_str(&format!(
                "    {}: linked={} flushing={} last_flow={:?}\n",
                pad.name(),
                pad.is_linked(),
                pad.pad_flags().contains(gst::PadFlags::FLUSHING),
                pad.last_flow_result()
            ));
        }
    }
    report
}

/// Whether the file at `path` has a video and an audio stream.
fn stream_kinds(path: &Path) -> (bool, bool) {
    let pipeline = gst::Pipeline::new();
    let src = gst::ElementFactory::make("filesrc")
        .property("location", path.to_str().expect("path is valid UTF-8"))
        .build()
        .expect("filesrc");
    let demux = gst::ElementFactory::make("qtdemux")
        .build()
        .expect("qtdemux");
    pipeline.add_many([&src, &demux]).unwrap();
    src.link(&demux).expect("filesrc -> qtdemux");

    let found: Arc<Mutex<(bool, bool)>> = Arc::default();
    let found_by_handler = Arc::clone(&found);
    let pipeline_weak = pipeline.downgrade();
    demux.connect_pad_added(move |_, pad| {
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        let media = pad
            .current_caps()
            .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
            .unwrap_or_default();
        if let Ok(mut found) = found_by_handler.lock() {
            found.0 |= media.starts_with("video/");
            found.1 |= media.starts_with("audio/");
        }
        // Drain the branch, so the demuxer goes on to its other pads.
        let Ok(sink) = gst::ElementFactory::make("fakesink").build() else {
            return;
        };
        if pipeline.add(&sink).is_ok() && sink.sync_state_with_parent().is_ok() {
            if let Some(sink_pad) = sink.static_pad("sink") {
                let _ = pad.link(&sink_pad);
            }
        }
    });
    let all_pads: Arc<AtomicBool> = Arc::default();
    let all_pads_by_handler = Arc::clone(&all_pads);
    demux.connect_no_more_pads(move |_| {
        all_pads_by_handler.store(true, Ordering::SeqCst);
    });

    pipeline
        .set_state(gst::State::Playing)
        .expect("qtdemux plays");
    let bus = pipeline.bus().expect("demux bus");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !all_pads.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(20)) else {
            continue;
        };
        match msg.view() {
            gst::MessageView::Eos(_) => break,
            gst::MessageView::Error(err) => {
                panic!("demuxing {} failed: {}", path.display(), err.error())
            }
            _ => {}
        }
    }
    pipeline.set_state(gst::State::Null).unwrap();
    let found = *found.lock().unwrap();
    found
}

/// One flow: build, start, wait for the end of the file, stop, and read the
/// recording.
async fn record_through_flow_start(cycle: u32, ts_path: PathBuf) {
    let media_root = tempfile::tempdir().expect("tempdir");
    let flow = recorder_flow(&ts_path);
    let events = EventBroadcaster::with_capacity(256);
    let mut event_rx = events.subscribe();

    common::bounded::stage(format!("cycle {cycle}: build"));
    let mut manager = common::manager::build_with(&flow, events, media_root.path().to_path_buf())
        .expect("PipelineManager builds");
    let demux_pads = watch_demux_pads(&manager);

    common::bounded::stage(format!("cycle {cycle}: start"));
    manager
        .start()
        .unwrap_or_else(|e| panic!("cycle {cycle}/{CYCLES}: the flow does not start: {e}"));

    common::bounded::stage(format!("cycle {cycle}: wait for EOS"));
    let mut errors = Vec::new();
    let reached_eos = tokio::time::timeout(EOS_TIMEOUT, async {
        loop {
            match event_rx.recv().await {
                Ok(StromEvent::PipelineEos { .. }) => break true,
                Ok(event @ StromEvent::PipelineError { .. }) => errors.push(format!("{event:?}")),
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break false,
            }
        }
    })
    .await
    .unwrap_or(false);

    // Before the stop, which clears what the report reads.
    let report = match demux_pads.lock() {
        Ok(pads) if !reached_eos => Some(stall_report(manager.pipeline(), &pads)),
        _ => None,
    };

    common::bounded::stage(format!("cycle {cycle}: stop"));
    manager.stop().expect("pipeline stops");

    if let Some(report) = report {
        // Straight to stderr too, so the CI log has it whatever happens next.
        use std::io::Write as _;
        let message = format!(
            "cycle {cycle}/{CYCLES}: no EOS within {EOS_TIMEOUT:?}; \
             pipeline errors: {errors:?}\n{report}"
        );
        let _ = writeln!(std::io::stderr(), "{message}");
        panic!("{message}");
    }
    assert!(reached_eos, "cycle {cycle}/{CYCLES}: no EOS: {errors:?}");

    // A wrong pad name would leave the demuxer on auto-tees and the recorder
    // unfed, so say which it was.
    {
        let pads = demux_pads.lock().expect("demux pads");
        for (pad, target) in EXPECTED_LINKS {
            assert!(
                pads.iter().any(|p| p.name == pad && p.peer == target),
                "cycle {cycle}/{CYCLES}: {pad} was not linked to {target}:\n{}",
                stall_report(manager.pipeline(), &pads)
            );
        }
    }

    common::bounded::stage(format!("cycle {cycle}: read the recording"));
    let files = recordings(media_root.path(), "dynamic");
    let recorded = files
        .first()
        .unwrap_or_else(|| panic!("cycle {cycle}/{CYCLES}: no recording was written"));
    let (has_video, has_audio) = stream_kinds(recorded);
    assert!(
        has_video && has_audio,
        "cycle {cycle}/{CYCLES}: recording has video={has_video}, audio={has_audio}"
    );
}

#[test]
fn a_demuxer_linked_to_a_recorder_records_on_every_flow_start() {
    gst::init().expect("GStreamer initialises");
    common::init_static_plugins();
    if !recorder::plugins_available() || !common::plugins_available(&["qtdemux"]) {
        return;
    }

    let source_dir = tempfile::tempdir().expect("tempdir");
    let ts_path = source_dir.path().join("source.ts");
    let path = ts_path.clone();
    common::bounded::run_bounded(move |progress| {
        progress.at("writing the source transport stream");
        write_transport_stream(&path);
    });

    // The bus watch is a glib signal watch, so it only dispatches while a main
    // loop runs. The real app has one; a test does not.
    let main_loop = gst::glib::MainLoop::new(None, false);
    let main_loop_thread = {
        let main_loop = main_loop.clone();
        std::thread::spawn(move || main_loop.run())
    };

    for cycle in 1..=CYCLES {
        let ts_path = ts_path.clone();
        common::bounded::run_async_within(CYCLE_TIMEOUT, move || {
            record_through_flow_start(cycle, ts_path)
        });
    }

    main_loop.quit();
    main_loop_thread.join().expect("main loop thread joins");
}
